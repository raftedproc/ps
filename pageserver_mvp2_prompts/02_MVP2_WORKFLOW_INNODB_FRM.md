# MVP-2 Workflow 2: Хуки версионирования `.frm` в InnoDB (`/git/mdb-13/storage/innobase`)

## Цель
Добавь в клиент Pageserver (`include/ps0client.h`, `os/ps0client.cc`) и обработчик DDL InnoDB (`handler/ha_innodb.cc`) автоматическую отправку `.frm` образов в `mdb_pageserver` при `CREATE TABLE`, `ALTER TABLE`, `RENAME TABLE` и `DROP TABLE`.

## Правила и минимизация сборок
- Изменяй только файлы внутри `/git/mdb-13/storage/innobase/`:
  - `include/pageserver_protocol.h`
  - `include/ps0client.h`
  - `os/ps0client.cc`
  - `handler/ha_innodb.cc`
- Перекомпилируй **только** `os/ps0client.cc.o` и `handler/ha_innodb.cc.o` в `/git/BuildOf_mdb-13`, обнови `libinnobase.a` и перелинкуй `/git/BuildOf_mdb-13/sql/mariadbd` (время сборки < 3 секунд).

## Спецификация изменений

### 1. Функции клиента в `include/ps0client.h` и `os/ps0client.cc`
```cpp
dberr_t ps_put_frm(const char *rel_path, bool deleted, const void *frm_buf,
                   size_t frm_len, uint64_t lsn) noexcept;
dberr_t ps_sync_table_frm(const char *norm_table_name, bool deleted,
                          uint64_t lsn) noexcept;
```
- `ps_sync_table_frm("db/table", deleted, lsn)`:
  - Строит относительный путь `./db/table.frm`.
  - Если `deleted == false`: читает файл `./db/table.frm` из `datadir` (до 1 МБ) и вызывает `ps_put_frm("./db/table.frm", false, data, len, lsn)`.
  - Если `deleted == true`: вызывает `ps_put_frm("./db/table.frm", true, nullptr, 0, lsn)`.

### 2. Точки вызова в `handler/ha_innodb.cc`
При `ps_is_enabled()`:
1. В `ha_innobase::create()` — после успешного создания таблицы в InnoDB (`create_table_info_t::create_table()`), если таблица не временная (`!create_info->tmp_table()`), вызывай `ps_sync_table_frm(name, false, log_sys.get_lsn())`.
2. В `ha_innobase::delete_table()` — после успешного удаления таблицы вызывай `ps_sync_table_frm(name, true, log_sys.get_lsn())`.
3. В `ha_innobase::rename_table(const char *from, const char *to)` — после успешного переименования вызывай `ps_sync_table_frm(from, true, log_sys.get_lsn())` и `ps_sync_table_frm(to, false, log_sys.get_lsn())`.
4. В `innodb_notify_tabledef_changed()` (вызывается MariaDB после коммита `ALTER TABLE`) — синхронизируй обновлённый `.frm` файл таблицы через `ps_sync_table_frm(..., false, log_sys.get_lsn())`.

## Верификация
```bash
# Компиляция только 2 объектных файлов + линковка mariadbd
/git/BuildOf_mdb-13/sql/mariadbd --no-defaults --version
```
