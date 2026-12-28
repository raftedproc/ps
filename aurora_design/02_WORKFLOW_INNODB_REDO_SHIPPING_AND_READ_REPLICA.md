# Workflow 2: Redo Shipping, Virtual Page Flushing, Instant Recovery и Read Replicas в InnoDB (`/git/mdb-13`)

## Цель
Подключить режим Aurora в InnoDB (`/git/mdb-13`, ветка `branching-pageserver-13.2`), чтобы:
1. Пишущий `mariadbd` отправлял батчи `mtr_t` в `mdb_pageserver` через `PS_OP_PUT_REDO` и не гонял 16 КБ грязные страницы по сети при сбросе `buf_pool`.
2. При старте на существующем или разветвлённом таймлайне `mariadbd` мгновенно поднимался без фазы сканирования `ib_logfile0`, откатывая незакоммиченные транзакции по Undo-страницам из `mdb_pageserver`.
3. Читающий `mariadbd` (`--innodb-read-only=1 --innodb-pageserver-replica=1`) на том же `timeline_id` автоматически подтягивал инвалидации страниц и `ReadView` из `mdb_pageserver`.

---

## Шаг 1. Клиентские функции в `storage/innobase/os/ps0client.cc` и `include/ps0client.h`

Добавить в `ps0client.cc`:
1. `bool ps_aurora_mode_enabled() noexcept` (включается при заданном `--innodb-pageserver-socket` и `--innodb-pageserver-aurora=1`).
2. `dberr_t ps_put_redo(lsn_t start_lsn, lsn_t cpl_lsn, const byte *buf, size_t len, uint64_t *min_replica_trx_id) noexcept`:
   - Собирает текущий снимок активных RW-транзакций из `trx_sys` (`max_trx_id`, `up_limit_id`, `active_trx_ids`) и отправляет `PS_OP_PUT_REDO` в `mdb_pageserver`.
3. `dberr_t ps_poll_updates(uint32_t replica_id, uint64_t oldest_view_trx_id, lsn_t *new_cpl_lsn) noexcept`:
   - Вызывает `PS_OP_POLL_UPDATES`, для каждой возвращённой пары `(space_id, page_no)` вызывает `buf_page_invalidate_from_pageserver(page_id_t(space_id, page_no))` и обновляет снимок `ReadView` реплики.

---

## Шаг 2. Перехват Redo-записи и Virtual Clean Release в InnoDB

1. **`storage/innobase/mtr/mtr0mtr.cc`**:
   - В `mtr_t::set_log_mode()`: если `ps_aurora_mode_enabled()` и режим равен `MTR_LOG_NO_REDO`, игнорировать отключение redo для постоянных таблиц, оставляя `MTR_LOG_ALL`.
2. **`storage/innobase/log/log0log.cc`**:
   - В `log_t::write_buf()`: при `ps_aurora_mode_enabled()` передавать сформированный буфер мини-транзакций `[write_lsn .. lsn]` в `ps_put_redo(...)`.
3. **`storage/innobase/buf/buf0flu.cc`**:
   - При `ps_aurora_mode_enabled()` отключить Doublewrite Buffer (`srv_use_doublewrite_buf = false`).
   - В `buf_flush_page()`: убедиться, что `bpage->newest_modification() <= log_sys.get_flushed_lsn()`, после чего завершить виртуальный сброс (`buf_page_io_complete` / снятие `oldest_modification`) без отправки 16 КБ страницы по сети.

---

## Шаг 3. Поддержка Aurora Read Replica (`buf0lru.cc` и `read0read.cc`)

1. В `storage/innobase/buf/buf0lru.cc` добавить хелпер `buf_page_invalidate_from_pageserver(page_id_t id)`:
   - Находит страницу в `buf_pool.page_hash`. Если страница есть и `buf_fix_count == 0`, освобождает её из `buf_pool`, чтобы следующее чтение подтянуло свежую страницу из `mdb_pageserver`. Если `buf_fix_count > 0`, ставит отметку для немедленного освобождения при `unfix`.
2. В `storage/innobase/read/read0read.cc` (`ReadView::open`):
   - Если сервер запущен как Read Replica (`srv_read_only_mode && ps_aurora_mode_enabled()`), перед открытием `ReadView` синхронизироваться с последним снимком из `ps_poll_updates(...)`, копируя `m_low_limit_id`, `m_up_limit_id` и список активных `m_ids`.

---

## Шаг 4. Быстрая инкрементальная сборка (без полного CMake reconfigure)

Скомпилировать только изменённые объектные файлы в `/git/BuildOf_mdb-13/storage/innobase/`, обновить `libinnobase.a` через `ar r` + `ranlib` и перелинковать `sql/mariadbd`.
