# Workflow 1: Расширение протокола, Redo Demuxer, `log_phys_t` Applier и реестр Read Replica в `mdb_pageserver`

## Цель
Научить `mdb_pageserver` (`/git/mariadb-branching`) принимать поток физических redo-записей MariaDB 13.2 (`PS_OP_PUT_REDO`), индексировать их по `(space_id, page_no, lsn)`, материализовывать 16 КБ страницы на лету при `PS_OP_GET_PAGE` и отдавать Read-Only репликам поток инвалидаций страниц и снимок активных транзакций (`PS_OP_POLL_UPDATES`).

**Важно**: На этом этапе не требуется пересборка C++ дерева `/git/mdb-13` — вся разработка и проверка идут на Rust в `/git/mariadb-branching` (`cargo test`).

---

## Шаг 1. Расширение протокола (`src/protocol.rs` и `/git/mdb-13/storage/innobase/include/pageserver_protocol.h`)

1. Добавить в `PsOpCode` две новые операции:
   - `PS_OP_PUT_REDO = 11`:
     * Запрос: `PsRequestHeader` (`timeline_id`, `lsn = cpl_lsn`, `value_len`) + `PsPutRedoHeader` + массив `active_trx_ids` + сырой буфер мини-транзакций `mtr_bytes`.
     * Ответ: `PsResponseHeader` (`status = PS_OK`, `lsn = cpl_lsn`, `value_len = 8`) + `min_replica_trx_id: u64` (для удержания `purge_sys` на Primary).
   - `PS_OP_POLL_UPDATES = 12`:
     * Запрос: `PsRequestHeader` (`timeline_id`, `lsn = since_lsn`, `page_no = replica_id`, `space_id = 0`) + `oldest_view_trx_id: u64`.
     * Ответ: `PsResponseHeader` (`lsn = current_cpl_lsn`) + `PsPollUpdatesHeader { cpl_lsn, max_trx_id, up_limit_id, n_active_trx, n_invalidated_pages }` + `active_trx_ids: [u64]` + `invalidated_pages: [(u32, u32)]`.

```rust
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct PsPutRedoHeader {
    pub start_lsn: u64,
    pub cpl_lsn: u64,
    pub max_trx_id: u64,
    pub up_limit_id: u64,
    pub n_active_trx: u32,
    pub redo_byte_len: u32,
}
```

---

## Шаг 2. Парсер и Applier физических Redo-записей MariaDB 13.2 (`src/redo_applier.rs`)

Реализовать модуль `src/redo_applier.rs`, точно воспроизводящий правила `/git/mdb-13/storage/innobase/include/mtr0types.h` и `/git/mdb-13/storage/innobase/log/log0recv.cc:320-617`:

1. **Декодер `mlog_decode_varint(buf: &[u8]) -> Option<(u32, usize)>`**:
   - `0xxxxxxx` (1 байт): `0..127`
   - `10xxxxxx xxxxxxxx` (2 байта): `(val & 0x3FFF) + 128` (`128..16511`)
   - `110xxxxx ...` (3 байта): `(val & 0x1FFFFF) + 16512` (`16512..2113663`)
   - `1110xxxx ...` (4 байта): `(val & 0x0FFFFFFF) + 2113664`
   - `11110xxx ...` (5 байт): `(val & 0x07FFFFFFFF) + 270549120`

2. **Демультиплексор потока `mtr_t` (`demux_mtr_batch`)**:
   - Итерирует по записям до терминатора `0x00` или `0x01`.
   - Для каждой записи определяет `(space_id, page_no)` (с учётом флага `same_page = (b & 0x80) != 0`) и группирует записи по `(space_id, page_no)` с сохранением начального смещения `last_offset`.
   - Возвращает список затронутых `(space_id, page_no)` для журнала инвалидации Read Replicas и список страничных патчей.

3. **Функция применения `apply_redo_slice_to_page(frame: &mut [u8], slice: &[u8], lsn: u64) -> Result<()>`**:
   - Реализует применение:
     * `FREE_PAGE (0x00)` и `INIT_PAGE (0x10)`;
     * `WRITE (0x30)` (`frame[last_offset..last_offset+llen].copy_from_slice(...)`);
     * `MEMSET (0x40)` (заполнение паттерном);
     * `MEMMOVE (0x50)` (`frame.copy_within(s..s+llen, last_offset)`);
     * `EXTENDED (0x20)` (`INIT_ROW_FORMAT_*`, `UNDO_INIT`, `UNDO_APPEND`, `INSERT_HEAP_*`, `INSERT_REUSE_*`, `DELETE_ROW_FORMAT_*`).
   - Обновляет `FIL_PAGE_LSN` (смещение `16..24`), хвост `FIL_PAGE_END_LSN_OLD_CHKSUM + 4` (`16380..16384`) и пересчитывает `CRC32C` страницы (`0..4` и `16376..16380`).

---

## Шаг 3. Интеграция в `src/pageserver.rs` и проверка

1. В `PageStore`:
   - Обрабатывать `PS_OP_PUT_REDO`: записывать запись `WAL_REC_REDO_BATCH = 6` в `pageserver.wal`, индексировать затронутые страницы в `Timeline::pages`, добавлять `(lsn, space_id, page_no)` в кольцевой буфер инвалидаций `Timeline::invalidation_log` и сохранять `ReadViewSnapshot`.
   - Обрабатывать `PS_OP_POLL_UPDATES`: возвращать все уникальные `(space_id, page_no)` из `invalidation_log` с `lsn > since_lsn` и текущий `ReadViewSnapshot`.
2. **Критерий верификации**:
   ```bash
   export PATH="/root/.cargo/bin:$PATH"
   RUSTFLAGS='-D warnings' cargo test --locked --bin mdb_pageserver
   ```
   Unit-тесты должны проверять:
   - декодирование `mlog_decode_varint` на всех 5 диапазонах длин;
   - применение `INIT_PAGE` + `WRITE` + `MEMSET` + `MEMMOVE` к 16 КБ странице и совпадение `CRC32C`;
   - реконструкцию страницы на историческом `req_lsn` (PITR по границе одной мини-транзакции) и работу `PS_OP_POLL_UPDATES`.
