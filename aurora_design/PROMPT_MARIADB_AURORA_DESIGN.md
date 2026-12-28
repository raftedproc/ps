# Промпт для генерации архитектурного дизайна и пошаговых Workflow реализации MariaDB Aurora (Redo-Driven Pageserver + Read Replicas + Instant Branching)

## Роль и задача
Ты — Principal Database Storage Architect. Твоя задача — спроектировать полноценный аналог архитектуры **Amazon Aurora MySQL** (*"The Log is the Database"*, Verbitski et al., SIGMOD 2017) с поддержкой мгновенного Copy-on-Write ветвления (в духе Neon) для **MariaDB 13.2** поверх уже созданного прототипа `mdb_pageserver` (`/git/mariadb-branching`, ветка `pageserver`) и патченного InnoDB (`/git/mdb-13`, ветка `branching-pageserver-13.2`).

Результатом работы должны стать:
1. Полный архитектурный дизайн-документ `/git/mariadb-branching/aurora_design/MARIADB_AURORA_ARCHITECTURE_DESIGN.md`.
2. Три независимых исполняемых инженерных промпта (Workflow 1, Workflow 2, Workflow 3) в `/git/mariadb-branching/aurora_design/` для реализации и E2E-проверки этой архитектуры с минимальным числом пересборок C++.

---

## Исходное состояние кодовой базы (отправная точка: MVP-2)

1. **Репозиторий `/git/mariadb-branching` (ветка `pageserver`)**:
   - Содержит `branchctl` и демон `mdb_pageserver` (`src/pageserver.rs`, `src/protocol.rs`).
   - Протокол `pageserver_protocol.h` / `src/protocol.rs` поддерживает операции `PS_OP_PING (1)`, `PS_OP_GET_PAGE (2)`, `PS_OP_PUT_PAGE (3)`, `PS_OP_BRANCH_CREATE (4)`, `PS_OP_TIMELINE_INFO (5)`, `PS_OP_LIST_SPACES (6)`, `PS_OP_SPACE_META (7)`, `PS_OP_PUT_FRM (8)`, `PS_OP_LIST_FRMS (9)`, `PS_OP_COMPACT (10)`.
   - Хранит в RAM 16-байтные дескрипторы `PageSlice { wal_offset, len, is_delta, chain_depth }` и читает данные через `pread` (`FileExt::read_exact_at`) из `pageserver.wal`.

2. **Репозиторий `/git/mdb-13` (ветка `branching-pageserver-13.2`)**:
   - Имеет клиент `storage/innobase/os/ps0client.cc` и хуки в `fil0fil.cc`, `buf0flu.cc`, `fsp0file.cc`, `fsp0sysspace.cc`, `srv0srv.cc`, `ha_innodb.cc`.
   - Сейчас работает в режиме **Page Shipping**: `mariadbd` ведёт локальный `ib_logfile0` и сбрасывает 16 КБ грязные страницы из `buf0flu.cc` в `mdb_pageserver` через `PS_OP_PUT_PAGE`.

---

## Обязательные архитектурные требования к режиму MariaDB Aurora (MVP-3)

Дизайн обязан строго и без домыслов решить следующие 7 инженерных задач:

1. **Отказ от сброса грязных страниц по сети ("The Log is the Database")**:
   - Перехватить запись redo-лога в `log0log.cc` (`log_t::write_buf` / `log_t::flush` / `log_write_up_to`) и отправлять батчи мини-транзакций (`mtr_t`) в `mdb_pageserver` новой операцией `PS_OP_PUT_REDO`.
   - Полностью отключить запись грязных страниц по сети при вытеснении из `buf_pool` (`buf0flu.cc` / `buf0lru.cc`) и отключить Doublewrite Buffer (`buf_dblwr`). Объяснить, как при этом продвигается `oldest_modification` во flush-листе `buf_pool`, чтобы `log_sys` не блокировался на нехватке места в кольцевом буфере и чтобы LRU мог вытеснять страницы без физического I/O.
   - Закрыть краевой случай `MTR_LOG_NO_REDO` (`mtr0types.h:50` — bulk insert и inplace DDL), чтобы ни одна изменённая страница не пропала при отключённом сбросе грязных страниц.

2. **Точный парсер и Applier физических Redo-записей MariaDB 13.2 (`MDEV-12353`) внутри `mdb_pageserver`**:
   - Описать бинарный формат мини-транзакций `mtr_t` в `/git/mdb-13/storage/innobase/include/mtr0types.h` (терминатор `0x00`/`0x01`, байт заголовка `same_page | type | len`, varint кодирование `space_id` и `page_no` в `mlog_decode_varint`).
   - Описать применение всех типов записей из `/git/mdb-13/storage/innobase/log/log0recv.cc:320-617` (`FREE_PAGE`, `INIT_PAGE`, `OPTION`, `WRITE`, `MEMSET`, `MEMMOVE`, `EXTENDED` подтипы `0..9`, а также `FILE_CREATE` / `FILE_DELETE` / `FILE_RENAME` / `FILE_MODIFY`) к 16 КБ буферу страницы внутри `mdb_pageserver`, включая пересчёт `FIL_PAGE_LSN` и `CRC32C` (`FIL_PAGE_SPACE_OR_CHKSUM` и хвост страницы).
   - Учесть особенность Page 0 (`FSP_HDR`): как `mdb_pageserver` и `mariadbd` синхронизируют размер табличного пространства (`FSP_SIZE`) при изменении Page 0 через redo-записи.

3. **Инвариант монотонности и целостности LSN (`VDL` / `VCL` / `CPL` как в AWS Aurora)**:
   - Ввести чёткое различие между:
     - `written_lsn` — последний LSN записанной мини-транзакции;
     - `CPL` (*Consistency Point LSN*) — последний LSN завершённой неделимой мини-транзакции (`mtr_t`), до которого страницы гарантированно структурно целостны (B-tree split не разорван посередине).
   - Читатели, Read Replicas и новые ветки всегда открываются строго на границе `CPL`.

4. **Мгновенный Crash Recovery (`0 с` Redo-фазы) и Online Branching / PITR без `BACKUP STAGE`**:
   - Описать, как при старте `mariadbd` (после `SIGKILL` Primary или при старте новой ветки на любом историческом `target_lsn`) пропускается `recv_recovery_from_checkpoint_start()`, поскольку `mdb_pageserver` отдаёт все страницы уже материализованными на `target_lsn`.
   - Показать, как при этом сохраняется полная транзакционная атомарность: незакоммиченные транзакции, чьи изменения попали в `mdb_pageserver` до `target_lsn`, автоматически откатываются штатным механизмом InnoDB `trx_rollback_active()` по страницам `undo001..003`, также читаемым из `mdb_pageserver`.
   - Показать, как `branchctl branch create --from main` в режиме Aurora работает за $O(1)$ без подключения к MySQL-порту/сокету источника и без `BACKUP STAGE`.

5. **Aurora Read Replicas (`1 Primary RW + N Read Replicas RO` на одном `timeline_id`)**:
   - Спроектировать протокол синхронизации Read-Only инстансов `mariadbd` (`--innodb-read-only=1 --innodb-pageserver-replica=1`), подключённых к тому же `timeline_id`, что и Primary:
     1. Как Primary передаёт в `mdb_pageserver` вместе с `PS_OP_PUT_REDO` список изменённых страниц `(space_id, page_no)` и компактный снимок активных транзакций (`ReadViewSnapshot`: `low_limit_id`, `up_limit_id`, `ids[]`).
     2. Как RO-реплика по `PS_OP_POLL_UPDATES(since_lsn)` инвалидирует устаревшие страницы в своём `buf_pool` (или обновляет их на месте, если страница не зафиксирована `buf_fix_count == 0`) и атомарно переключает свой `read_lsn` и `ReadView`.
     3. **Защита от гонки с Purge на Primary (Undo Retention Lease)**: что произойдёт, если на RO-реплике выполняется долгий `SELECT`, а Primary запустил `trx_purge` и перезаписал Undo-страницы? Спроектировать механизм регистрации `replica_min_trx_no` / `replica_read_lsn` в `mdb_pageserver`, удерживающий `purge_sys` на Primary от удаления Undo-записей, нужных активным запросам RO-реплик.

6. **Отказоустойчивое шардированное хранение (Protection Groups и кворум $4/6$ без Raft)**:
   - Описать разбиение пространства страниц на Protection Groups по `(space_id, page_no >> 16)`, кворум записи $4/6$ (или $2/3$) в 3 AZ с эпохальным fencing писателя (`epoch_id`), вычисление `VCL` и дотягивание пропущенных redo-сегментов между узлами хранения.

7. **Разбиение на 3 исполняемых Workflow-промпта**:
   - **Workflow 1 (`01_WORKFLOW_REDO_PROTOCOL_AND_APPLIER.md`)**: Расширение `pageserver_protocol.h` / `src/protocol.rs` и реализация Redo Demuxer + `log_phys_t` Applier + ReadView/Invalidation реестра в `mdb_pageserver` (Rust) с unit-тестами всех типов redo-записей MariaDB 13.2.
   - **Workflow 2 (`02_WORKFLOW_INNODB_REDO_SHIPPING_AND_READ_REPLICA.md`)**: Хуки в `/git/mdb-13` (`log0log.cc`, `mtr0mtr.cc`, `buf0flu.cc`, `log0recv.cc`, `srv0srv.cc`, `read0read.cc`) для Redo Shipping, пропуска Redo Recovery, virtual page flushing и поллинга инвалидаций на Read Replica.
   - **Workflow 3 (`03_WORKFLOW_BRANCHCTL_AND_AURORA_E2E.md`)**: Интеграция в `branchctl` (мгновенное ветвление без `BACKUP STAGE`, команда запуска Read Replica `branchctl replica create`) и сквозной E2E-тест `tests/aurora.rs`.
