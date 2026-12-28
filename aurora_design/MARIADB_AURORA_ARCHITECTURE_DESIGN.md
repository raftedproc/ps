# MariaDB Aurora (MVP-3): Архитектурный дизайн Redo-Driven Pageserver, мгновенного ветвления и Read Replicas

**Статус:** Архитектурная спецификация  
**Базовые репозитории:** `/git/mdb-13` (ветка `branching-pageserver-13.2`), `/git/mariadb-branching` (ветка `pageserver`)

---

## 1. Архитектурный переход: от Page Shipping (MVP-2) к "The Log is the Database" (Aurora MVP-3)

В реализованных ранее фазах MVP-1 и MVP-2 `mariadbd` работал в режиме **Page Shipping**: InnoDB продолжал вести локальный `ib_logfile0`, а в `mdb_pageserver` отправлял 16 КБ грязные страницы из `buf0flu.cc` (`PS_OP_PUT_PAGE`). Это порождало 4 фундаментальных отличия от настоящей **AWS Aurora MySQL**:
1. **Двойная запись и сетевой трафик**: `mariadbd` сначала писал `mtr_t` в локальный `ib_logfile0`, а затем при сбросе `buf_pool` гнал 16 КБ страницы в `mdb_pageserver`.
2. **Необходимость `BACKUP STAGE` при онлайн-ветвлении**: поскольку свежие изменения до сброса `buf_pool` жили только в RAM Primary и в его локальном `ib_logfile0`, перед созданием онлайн-ветки `branchctl` был вынужден брать `BACKUP STAGE BLOCK_COMMIT` и принудительно сбрасывать грязные страницы в `mdb_pageserver`.
3. **Дискретность PITR**: создать ветку `--lsn` можно было только на границы сброса страниц, а не на произвольную закоммиченную транзакцию.
4. **Отсутствие Read Replicas на одной ветке**: без потоковой передачи `mtr_t` и `ReadView` нельзя запустить несколько читающих `mariadbd` (`--innodb-read-only=1`) на том же `timeline_id` с миллисекундным лагом.

В режиме **MariaDB Aurora (MVP-3)** архитектура приводится в точное соответствие с принципом *"The Log is the Database"* (Verbitski et al., SIGMOD 2017):

```text
+-----------------------------------------------------------------------------------+
| Primary Compute (mariadbd RW, timeline_id = T)                                    |
|                                                                                   |
|  - Не пишет грязные страницы по сети (buf0flu: Virtual Clean Release)             |
|  - Doublewrite Buffer отключён (srv_use_doublewrite_buf = false)                  |
|  - На log_write_up_to(lsn) отправляет батч mtr_t + ReadView в mdb_pageserver      |
+-----------------------------------------+-----------------------------------------+
                                          |
                          1. PS_OP_PUT_REDO(timeline_id=T,
                             start_lsn, cpl_lsn, mtr_bytes, active_trx_ids[])
                                          v
+-----------------------------------------------------------------------------------+
| mdb_pageserver (Quorum Storage + Redo Demuxer + Page Materializer)                |
|                                                                                   |
|  - Хранит поток mtr_t в pageserver.wal и двигает CPL (Consistency Point LSN)      |
|  - Демультиплексирует записи mtr_t по (space_id, page_no, lsn)                    |
|  - При PS_OP_GET_PAGE(T, space, page, req_lsn) накатывает log_phys_t (MDEV-12353) |
|    на базовую страницу <= req_lsn и штампует FIL_PAGE_LSN + CRC32C                |
|  - Хранит актуальный ReadViewSnapshot и Undo-lease активных Read Replicas         |
+-------------------+-------------------------------------------+-------------------+
                    |                                           |
     2. PS_OP_POLL_UPDATES(since_lsn)            3. PS_OP_BRANCH_CREATE(src=T, dst=T2,
        -> invalidated (space, page)[]              branch_lsn <= CPL) за O(1)
        + ReadViewSnapshot + cpl_lsn                без обращения к Primary (0 мс паузы)
                    v                                           v
+---------------------------------------+   +---------------------------------------+
| N x Aurora Read Replicas              |   | Child Branch Compute                  |
| (mariadbd --innodb-read-only=1,       |   | (mariadbd RW, timeline_id = T2)       |
|  timeline_id = T)                     |   |                                       |
|                                       |   | - Пропускает recv_recovery (0 с Redo) |
| - Инвалидирует страницы в buf_pool    |   | - На старте выполняет только откат    |
| - Читает свежие страницы из Pageserver|   |   незакоммиченных trx по Undo         |
+---------------------------------------+   +---------------------------------------+
```

---

## 2. Физический формат Redo-записей MariaDB 13.2 (`MDEV-12353`) и устройство Applier'а в `mdb_pageserver`

### 2.1. Почему `mdb_pageserver` не нуждается в `dict_index_t`
В MariaDB 10.5+ / 13.2 (`storage/innobase/include/mtr0types.h:54-120`, `storage/innobase/log/log0recv.cc:320-617`) весь поток redo-лога состоит из последовательности мини-транзакций (`mtr_t`), каждая из которых завершается однобайтовым терминатором **`0x00`** (конец потока/блока) или **`0x01`** (граница завершённой мини-транзакции — **Consistency Point LSN, `CPL`**).

Каждая запись внутри `mtr_t` кодируется следующим образом:
1. **Первый байт `b` (`b != 0x00 && b != 0x01`)**:
   - Бит 7 (`b & 0x80`): флаг `same_page`.
     * Если `same_page == 0` — за заголовком длины следуют два varint-числа (`1..5` байт каждое, `mlog_decode_varint`): **`space_id`** и **`page_no`**, а текущий курсор смещения на странице `last_offset` сбрасывается в `0`.
     * Если `same_page == 1` на самой первой записи мини-транзакции — это файловая операция `FILE_*` (`FILE_CREATE`, `FILE_DELETE`, `FILE_RENAME`, `FILE_MODIFY`) для `(space_id, page_no = 0)`.
     * Если `same_page == 1` после страничной записи — запись относится к тому же `(space_id, page_no)`, что и предыдущая, а `space_id` и `page_no` опущены.
   - Биты `6..4` (`b & 0x70`): тип операции:
     * `0x00` (`FREE_PAGE`): страница освобождена (`last_offset = 1`);
     * `0x10` (`INIT_PAGE`): обнуление 16 КБ буфера `frame`, запись `page_no` по смещению `FIL_PAGE_OFFSET (4)`, `0xFF..FF` в `FIL_PAGE_PREV (8..16)`, `space_id` в `FIL_PAGE_SPACE_ID (34)`, установка `last_offset = FIL_PAGE_TYPE (24)`;
     * `0x20` (`EXTENDED`): страничные операции по подтипу `*l`:
       - `0` (`INIT_ROW_FORMAT_REDUNDANT`), `1` (`INIT_ROW_FORMAT_DYNAMIC`) — инициализация заголовка индексной страницы `page_create_low`;
       - `2` (`UNDO_INIT`), `3` (`UNDO_APPEND`) — инициализация и дозапись в страницу Undo-лога;
       - `4..7` (`INSERT_HEAP_REDUNDANT`, `INSERT_REUSE_REDUNDANT`, `INSERT_HEAP_DYNAMIC`, `INSERT_REUSE_DYNAMIC`) — вставка записи в слот/кучу B-tree страницы со сдвигом байтов заголовка от `prev_rec`;
       - `8..9` (`DELETE_ROW_FORMAT_REDUNDANT`, `DELETE_ROW_FORMAT_DYNAMIC`) — удаление записи со страницы и добавление её в список свободных записей `PAGE_FREE`;
       - `10` (`TRIM_PAGES`) — усечение табличного пространства;
     * `0x30` (`WRITE`): `last_offset += decode_varint(l)`, затем `memcpy(frame + last_offset, l, llen)`, `last_offset += llen`;
     * `0x40` (`MEMSET`): `last_offset += decode_varint(l)`, `len = decode_varint(l)`, заполнение `frame[last_offset .. last_offset + len]` паттерном `l[0..rlen]`, `last_offset += len`;
     * `0x50` (`MEMMOVE`): `last_offset += decode_varint(l)`, `len = decode_varint(l)`, декодирование относительного смещения источника `s` и `memmove(frame + last_offset, frame + s, len)`;
     * `0x70` (`OPTION`): `OPT_PAGE_CHECKSUM` (5 байт: подтип `0` + 4 байта контрольной суммы CRC32C для верификации).
   - Биты `3..0` (`b & 0x0F`): длина записи `rlen` (если `1..15` — прямое значение; если `0` — далее следует varint `1..3` байта, к которому прибавляется `16`).

### 2.2. Индексация и материализация страниц в `mdb_pageserver`
В `src/pageserver.rs` структура `PageSlice` расширяется типом записи:
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceKind {
    FullImage = 0, // Полный 16 КБ образ страницы
    ByteDelta = 1, // Побайтовая дельта MVP-2
    RedoRecord = 2, // Индивидуальная страничная запись (или пачка записей одной страницы из mtr_t)
}

#[derive(Debug, Clone, Copy)]
pub struct PageSlice {
    pub wal_offset: u64,
    pub len: u32,
    pub kind: SliceKind,
    pub chain_depth: u8,
}
```
1. **На приёме `PS_OP_PUT_REDO(timeline_id, start_lsn, cpl_lsn, mtr_stream)`**:
   - `mdb_pageserver` дописывает сырой `mtr_stream` в `pageserver.wal`.
   - Демультиплексор проходит по мини-транзакциям в `mtr_stream`:
     * группирует последовательные записи одной страницы `(space_id, page_no)` внутри `mtr_t` в компактный срез `SliceKind::RedoRecord`;
     * вставляет `PageSlice` в `timeline.pages[(space_id, page_no)]` под ключом `mtr_end_lsn`;
     * если запись имеет тип `INIT_PAGE`, `chain_depth` сбрасывается в `1` (так как `INIT_PAGE` полностью пересоздаёт страницу с нуля и не требует чтения предыдущих версий!).
     * если запись меняет заголовок `FSP_SIZE` на Page 0 (`space_id, page_no = 0`, смещение `FSP_HEADER_OFFSET + FSP_SIZE`), автоматически обновляется `timeline.space_meta[space_id].n_pages`.
   - Если `chain_depth` для `(space_id, page_no)` достигает порога `MAX_REDO_CHAIN_DEPTH` (например, `16`), `mdb_pageserver` материализует страницу и сохраняет `FullImage` (или `ByteDelta`), удерживая время любого будущего `PS_OP_GET_PAGE` в пределах микросекунд.
2. **Финализация страницы при отдаче в `PS_OP_GET_PAGE`**:
   - После накатки цепочки `RedoRecord` до `req_lsn` в 16 КБ буфер `frame`:
     * в `frame[FIL_PAGE_LSN .. FIL_PAGE_LSN + 8]` (смещение 16..24) записывается big-endian `applied_lsn`;
     * в `frame[FIL_PAGE_END_LSN_OLD_CHKSUM + 4 .. + 8]` (последние 4 байта страницы, смещение `16380..16384`) записывается младшие 32 бита `applied_lsn`;
     * вычисляется `crc32c` содержимого страницы (`frame[4..26]` и `frame[38..16376]`) и записывается в `frame[FIL_PAGE_SPACE_OR_CHKSUM .. + 4]` (смещение `0..4`) и `frame[16376..16380]`.

---

## 3. Архитектура на стороне InnoDB (`/git/mdb-13`): Virtual Page Flushing и отключение Redo Recovery

### 3.1. Как отключить запись грязных страниц по сети, не сломав `buf_pool` и `log_sys`
В классическом InnoDB грязные страницы лежат в списке `buf_pool.flush_list` в порядке возрастания `oldest_modification`. Если просто перестать их сбрасывать в `buf0flu.cc`, возникнут две проблемы:
1. `buf_pool.get_oldest_modification()` перестанет расти, и `log_sys` решит, что кольцевой буфер `ib_logfile0` переполнен, заблокировав все транзакции в `log_free_check()`.
2. `buf_LRU` не сможет вытеснить страницу, пока у неё `oldest_modification != 0`.

**Решение в MariaDB Aurora (`Virtual Clean Release` в `buf0flu.cc`)**:
- В `buf_flush_page()` (`storage/innobase/buf/buf0flu.cc`):
  1. Если включён режим Aurora (`ps_aurora_mode_enabled()`), перед «сбросом» страницы проверяется:
     $$\text{bpage->newest\_modification()} \le \text{log\_sys.get\_flushed\_lsn()}$$
     (если нет — вызывается `log_write_up_to(bpage->newest_modification(), true)`).
  2. Так как все redo-записи этой страницы до `newest_modification` уже гарантированно сохранены и проиндексированы в `mdb_pageserver`:
     * для обычных страниц (`page_no > 0`) **сетевой вызов `ps_put_page` пропускается целиком** — вместо него сразу вызывается `buf_page_io_complete(bpage)` / `flush_complete()`, который снимает `oldest_modification = 0` и удаляет страницу из `flush_list` за 0 наносекунд I/O!
     * для `page_no == 0` (`FSP_HDR`) дополнительно обновляется локальный размер sparse-заглушки, если `FSP_SIZE` вырос.
- **Обработка `MTR_LOG_NO_REDO` (`storage/innobase/mtr/mtr0mtr.cc`)**:
  - Когда `ps_aurora_mode_enabled() == true`, в `mtr_t::release_unlogged()` модифицированные страницы постоянных табличных пространств (`block->page.id().space() < SRV_TMP_SPACE_ID`) штампуются текущим `log_sys.get_lsn()` и передаются в `ps_stage_redo_page(...)`. Это гарантирует, что bulk-load и `ALTER TABLE ... ALGORITHM=INPLACE` всегда проходят через Redo-поток в `mdb_pageserver` без генерации лишнего локального redo-лога.

### 3.2. Мгновенный старт (`0 с` Redo Recovery) и откат незакоммиченных транзакций по Undo
Когда `mariadbd` стартует в режиме Aurora на ветке `timeline_id` (после `SIGKILL` Primary или при создании новой ветки на произвольном `target_lsn`):
1. В `srv0start.cc` `mariadbd` запрашивает у `mdb_pageserver` `PS_OP_TIMELINE_INFO(timeline_id)` и получает последний целостный `cpl_lsn` (либо использует переданный `--innodb-read-lsn=<target_lsn>`).
2. Вызов `recv_recovery_from_checkpoint_start()` пропускается (`log_sys.set_recovered_lsn(cpl_lsn)`), так как любая страница (`ibdata1`, `undo001..003`, `.ibd`), прочитанная через `PS_OP_GET_PAGE`, возвращается из `mdb_pageserver` уже с применёнными redo-записями до `cpl_lsn`!
3. Сразу после открытия табличных пространств `trx_lists_init_at_db_start()` читает заголовки сегментов Undo (`TRX_UNDO_STATE == TRX_UNDO_ACTIVE`) из `mdb_pageserver`, обнаруживает все транзакции, которые не успели закоммититься к моменту `cpl_lsn`, и откатывает их штатным `trx_rollback_active()`, генерируя компенсационные redo-записи уже в текущем таймлайне.

---

## 4. Архитектура Aurora Read Replicas (`1 Primary RW + N Read Replicas RO`)

Чтобы запустить $N$ читающих серверов `mariadbd` на том же самом `timeline_id`, что и пишущий Primary, с миллисекундным лагом и без репликации binlog, решаются 3 задачи:

### 4.1. Передача инвалидаций страниц и `ReadViewSnapshot`
На каждом `PS_OP_PUT_REDO` Primary прикладывает к пакету:
```c
#pragma pack(push, 1)
struct PsReadViewHeader {
  uint64_t cpl_lsn;          /* LSN границы мини-транзакции */
  uint64_t max_trx_id;       /* trx_sys.get_max_trx_id() */
  uint64_t up_limit_id;      /* m_up_limit_id: все trx_id < up_limit_id закоммичены */
  uint32_t n_active_trx;     /* число активных RW транзакций в массиве ниже */
  uint32_t n_dirtied_pages;  /* число уникальных (space_id, page_no), изменённых в этом батче */
  /* далее: uint64_t active_trx_ids[n_active_trx] */
  /* далее: struct { uint32_t space_id; uint32_t page_no; } dirtied_pages[n_dirtied_pages] */
};
#pragma pack(pop)
```

### 4.2. Цикл синхронизации на Read Replica (`ps_replica_poll_thread`)
На Read Replica (`--innodb-read-only=1 --innodb-pageserver-replica=1`) фоновый поток каждые $2\text{ мс}$ (или перед открытием нового `ReadView`, если прошло $> 1\text{ мс}$) вызывает **`PS_OP_POLL_UPDATES(timeline_id, last_seen_lsn, replica_oldest_view_trx_id)`**:
1. Получив список изменённых `(space_id, page_no)` между `last_seen_lsn` и новым `cpl_lsn`:
   - Для каждой страницы `(space_id, page_no)`, присутствующей в локальном `buf_pool` реплики:
     * помечает страницу флагом `bpage->set_stale()` или, если `bpage->buf_fix_count() == 0`, немедленно вытесняет её из `buf_pool.page_hash` (`buf_LRU_free_page`), чтобы следующее обращение прочитало из `mdb_pageserver` свежую версию страницы на `cpl_lsn`.
2. Атомарно обновляет на реплике `ps_set_read_lsn(cpl_lsn)` и глобальный эталонный `ReadViewSnapshot` (`trx_sys`), из которого мгновенно копируются `ReadView` для всех новых `SELECT` на реплике.

### 4.3. Защита Read Replicas от преждевременного Purge Undo-страниц на Primary
Если на Read Replica выполняется долгий аналитический `SELECT` с `ReadView`, открытым на `view_low_limit_no`, а Primary тем временем выполнит `trx_purge` и перезапишет Undo-страницы старых транзакций, запрос на реплике увидит повреждённую цепочку версий.
- **Решение (Undo Retention Lease в `mdb_pageserver`)**:
  - В каждом `PS_OP_POLL_UPDATES` каждая Read Replica сообщает свой `replica_id`, `replica_read_lsn` и минимальный `oldest_view_trx_no` среди своих открытых `ReadView` (с TTL lease = 10 с).
  - `mdb_pageserver` возвращает Primary в ответе на `PS_OP_PUT_REDO` минимальный удерживаемый репликами `min_replica_trx_no` и удерживает в `retain_lsns` минимальный `replica_read_lsn`.
  - На Primary координатор `trx_purge` ограничивает свой `purge_view` сверху значением `min_replica_trx_no`, гарантируя, что ни одна Undo-запись, видимая активному запросу на живой Read Replica, не будет очищена.

---

## 5. Разбиение реализации на 3 независимых Workflow

Вся реализация разбита на 3 изолированных этапа в `/git/mariadb-branching/aurora_design/`:
1. **Workflow 1 (`01_WORKFLOW_REDO_PROTOCOL_AND_APPLIER.md`)**: Расширение бинарного протокола (`PS_OP_PUT_REDO = 11`, `PS_OP_POLL_UPDATES = 12`), парсер и Applier физических redo-записей `log_phys_t` в `mdb_pageserver` и реестр `ReadViewSnapshot` / инвалидаций страниц.
2. **Workflow 2 (`02_WORKFLOW_INNODB_REDO_SHIPPING_AND_READ_REPLICA.md`)**: Интеграция в `/git/mdb-13` (перехват `log0log.cc`, `Virtual Clean Release` в `buf0flu.cc`, пропуск `recv_recovery`, синхронизация `ReadView` и инвалидация `buf_pool` на Read Replicas).
3. **Workflow 3 (`03_WORKFLOW_BRANCHCTL_AND_AURORA_E2E.md`)**: Обновление `branchctl` (мгновенное ветвление без `BACKUP STAGE`, запуск Read Replicas `branchctl replica create`) и сквозной E2E-тест `tests/aurora.rs`.
