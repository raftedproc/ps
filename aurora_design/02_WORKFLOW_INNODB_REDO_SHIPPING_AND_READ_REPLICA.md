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
   - В `mtr_t::commit_log()` и `mtr_t::release_unlogged()`: при `ps_aurora_mode_enabled()` помещать изменённые страницы постоянных табличных пространств в коалесцирующий буфер `ps_stage_redo_page(...)`.
2. **`storage/innobase/trx/trx0trx.cc`, `handler/ha_innodb.cc` и `buf/buf0flu.cc`**:
   - На границах SQL-стейтментов (`ha_innobase::external_lock` при `F_UNLCK`), коммите транзакций (`trx_t::commit_in_memory`) и чекпоинтах (`buf_flush_sync_batch`) отправлять накопленный батч через `ps_flush_redo_up_to(...)`.
3. **`storage/innobase/fil/fil0fil.cc` и `log/log0log.cc`**:
   - В `fil_space_t::io()`: для страниц `logical_page_no > 0`, уже находящихся в `ps_has_shadow_page`, выполнять `Virtual Clean Release` без отправки 16 КБ страницы по сети.
   - В `log_t::flush()`: пропускать физический `log.flush()` локального `ib_logfile0` в режиме Aurora.

---

## Шаг 3. Поддержка Aurora Read Replica (`os/ps0client.cc` и `read/read0read.cc`)

1. В `storage/innobase/os/ps0client.cc` (`ps_replica_poll_and_sync_view`):
   - Вызывать `PS_OP_POLL_UPDATES`, для каждой инвалидированной страницы `(space_id, page_no)`, присутствующей в `buf_pool.page_hash`, подтягивать актуальный 16 КБ фрейм из `mdb_pageserver` и обновлять `bpage->frame` под `bpage->lock.x_lock()`.
2. В `storage/innobase/read/read0read.cc` (`ReadViewBase::snapshot` и `trx_sys_t::clone_oldest_view`):
   - Если сервер запущен как Read Replica (`ps_replica_mode_enabled()`), перед открытием `ReadView` синхронизироваться со снимком из `ps_replica_poll_and_sync_view(...)`, а на Primary ограничивать `clone_oldest_view` значением `ps_get_min_replica_trx_id()`.

---

## Шаг 4. Быстрая инкрементальная сборка (без полного CMake reconfigure)

Скомпилировать только изменённые объектные файлы в `/git/BuildOf_mdb-13/storage/innobase/`, обновить `libinnobase.a` через `ar r` + `ranlib` и перелинковать `sql/mariadbd`.
