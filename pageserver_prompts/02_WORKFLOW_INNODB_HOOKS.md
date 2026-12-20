# Workflow 2: Подмена слоя страниц в InnoDB (`/git/mdb-13/storage/innobase`)

## Роль и цель
Модифицируй движок InnoDB непосредственно в `/git/mdb-13/storage/innobase`, чтобы он читал и сбрасывал страницы табличных пространств через `mdb_pageserver` по протоколу `/git/mdb-13/storage/innobase/include/pageserver_protocol.h`, а локальные `.ibd` / `ibdata1` файлы держал как разреженные (sparse) заглушки, содержащие только страницу 0 (`FSP_HDR`).

## Правила выполнения и минимизации сборок
1. **Используй существующее дерево сборки `/git/BuildOf_mdb-13`**:
   - В `/git/BuildOf_mdb-13` уже сконфигурирована сборка `RelWithDebInfo` с `PLUGIN_INNOBASE=STATIC`.
   - **ЗАПРЕЩЕНО** запускать `cmake` с нуля, менять `CMakeCache.txt`, делать `make clean` или редактировать файлы за пределами `/git/mdb-13/storage/innobase/`.
2. **Минимум сборок (не более 2 вызовов за весь Workflow)**:
   - Сначала внеси все изменения и тщательно проверь их глазами.
   - Сборка №1 (быстрая проверка компиляции только библиотеки `innobase` без линковки `mariadbd`):
     `cmake --build /git/BuildOf_mdb-13 --target innobase -j$(nproc)`
   - Сборка №2 (финальная линковка `mariadbd` один раз после успешной сборки `innobase`):
     `cmake --build /git/BuildOf_mdb-13 --target mariadbd -j$(nproc)`
3. **Обратная совместимость**:
   - Если `--innodb-pageserver-socket` не задан (пустой или `NULL`), InnoDB должен работать на 100% штатно без каких-либо изменений поведения.

---

## Точные изменения в `/git/mdb-13/storage/innobase`

### 1. Клиент Pageserver (`include/ps0client.h` и `os/ps0client.cc`)
Создай `/git/mdb-13/storage/innobase/include/ps0client.h` и `/git/mdb-13/storage/innobase/os/ps0client.cc` и добавь `os/ps0client.cc` в список `INNOBASE_SOURCES` в `/git/mdb-13/storage/innobase/CMakeLists.txt`.

Интерфейс `include/ps0client.h`:
```cpp
#ifndef ps0client_h
#define ps0client_h

#include "univ.i"
#include "db0err.h"
#include "pageserver_protocol.h"

extern char *srv_pageserver_socket;
extern ulonglong srv_timeline_id;
extern ulonglong srv_read_lsn;

inline bool ps_is_enabled() noexcept
{
  return srv_pageserver_socket != nullptr && srv_pageserver_socket[0] != '\0';
}

dberr_t ps_get_page(uint32_t space_id, uint32_t page_no, uint64_t req_lsn,
                    void *buf, size_t len, bool *found) noexcept;

dberr_t ps_put_page(uint32_t space_id, uint32_t page_no, uint64_t lsn,
                    const void *buf, size_t len) noexcept;

dberr_t ps_send_space_meta(uint32_t space_id, uint32_t size_in_pages,
                           bool deleted, const char *rel_path,
                           uint64_t lsn) noexcept;

#endif /* ps0client_h */
```

Детали реализации `os/ps0client.cc`:
- Используй потоково-локальный дескриптор сокета (`thread_local int tls_ps_fd = -1;`) с автоматическим переподключением (`AF_UNIX`, `SOCK_STREAM`) к `srv_pageserver_socket` при первой отправке или после `EPIPE`/`ECONNRESET`.
- Напиши надёжные хелперы `write_all(int fd, const void *buf, size_t len)` и `read_all(int fd, void *buf, size_t len)` с обработкой `EINTR` и частичных чтений/записей.
- В `ps_get_page`:
  - Если `req_lsn == 0` или `req_lsn == UINT64_MAX`, используй `srv_read_lsn` (по умолчанию `UINT64_MAX`).
  - Отправляй `PsRequestHeader{PS_MAGIC, PS_OP_GET_PAGE, {0}, srv_timeline_id, 0, space_id, page_no, eff_req_lsn, static_cast<uint32_t>(len)}`.
  - Если `resp.status == PS_STATUS_OK`: вычитывай `resp.payload_len` байт в `buf` (если `resp.payload_len < len`, остаток обнуляй `memset`), выставляй `*found = true`, возвращай `DB_SUCCESS`.
  - Если `resp.status == PS_STATUS_NOT_FOUND`: выставляй `*found = false`, возвращай `DB_SUCCESS`.
  - Иначе закрывай `tls_ps_fd` и возвращай `DB_IO_ERROR`.

### 2. Системные переменные (`include/srv0srv.h`, `srv/srv0srv.cc`, `handler/ha_innodb.cc`)
В `srv/srv0srv.cc` определи:
```cpp
char *srv_pageserver_socket = nullptr;
ulonglong srv_timeline_id = 1;
ulonglong srv_read_lsn = ~0ULL;
```
В `handler/ha_innodb.cc` зарегистрируй 3 read-only переменные командной строки и добавь их в массив `innobase_system_variables`:
- `MYSQL_SYSVAR_STR(pageserver_socket, srv_pageserver_socket, PLUGIN_VAR_OPCMDARG | PLUGIN_VAR_READONLY, "Unix domain socket path for InnoDB Pageserver", NULL, NULL, NULL);`
- `MYSQL_SYSVAR_ULONGLONG(timeline_id, srv_timeline_id, PLUGIN_VAR_RQCMDARG | PLUGIN_VAR_READONLY, "Timeline ID for InnoDB Pageserver", NULL, NULL, 1, 1, ~0ULL, 0);`
- `MYSQL_SYSVAR_ULONGLONG(read_lsn, srv_read_lsn, PLUGIN_VAR_RQCMDARG | PLUGIN_VAR_READONLY, "Upper bound LSN for InnoDB Pageserver page reads", NULL, NULL, ~0ULL, 1, ~0ULL, 0);`

### 3. Обход Doublewrite Buffer (`buf/buf0flu.cc`)
В `buf_page_t::flush()` (`storage/innobase/buf/buf0flu.cc`, строка ~901):
Подключи `#include "ps0client.h"` и измени условие:
```cpp
if ((s & LRU_MASK) == REINIT || !space->use_doublewrite() || ps_is_enabled())
```
чтобы при включённом Pageserver сброс страниц шёл напрямую через `space->io(...)`, не попадая в `buf_dblwr.add_to_batch(...)`.

### 4. Перехват `fil_space_t::io()` и метаданных tablespace (`fil/fil0fil.cc`)
Подключи `#include "ps0client.h"` и `#include "log0log.h"` в `fil/fil0fil.cc`:
1. В `fil_space_t::io()` (`storage/innobase/fil/fil0fil.cc`, строка ~2808):
   - До цикла сдвига `p -= node->size` (строка ~2827) сохрани логический номер страницы в tablespace:
     `const uint32_t logical_page_no = static_cast<uint32_t>(offset >> srv_page_size_shift);`
   - В ветке `else` перед `err = os_aio(...)` (строка ~2894), если `ps_is_enabled() && !is_temporary()`:
     - **Если `type.is_write()`**:
       - Вычисли LSN страницы:
         ```cpp
         uint64_t page_lsn = mach_read_from_8(static_cast<const byte*>(buf) + FIL_PAGE_LSN);
         const uint64_t cur_lsn = log_sys.get_lsn();
         if (page_lsn == 0 || page_lsn < cur_lsn)
           page_lsn = std::max<uint64_t>(page_lsn, log_sys.get_flushed_lsn());
         ```
       - Отправь страницу в Pageserver:
         `err = ps_put_page(id, logical_page_no, page_lsn, buf, len);`
       - Если `logical_page_no == 0 && err == DB_SUCCESS`:
         - Также запиши страницу 0 в локальный stub-файл:
           `os_file_write_func(type, node->name, node->handle, buf, offset, len);`
         - И отправь метаданные tablespace:
           `ps_send_space_meta(id, size, false, node->name, page_lsn);`
       - Для `logical_page_no > 0` локальную запись на диск **не вызывай**.
       - Корректно заверши запрос:
         ```cpp
         if (type.is_async()) {
           IORequest{bpage, type.slot, node, type.type}.write_complete(
             err == DB_SUCCESS ? 0 : EIO);
           return {err, node};
         }
         goto release_sync_write;
         ```
     - **Если `type.is_read()`**:
       - Вызови:
         ```cpp
         bool found = false;
         err = ps_get_page(id, logical_page_no, srv_read_lsn, buf, len, &found);
         if (err == DB_SUCCESS && !found) {
           if (logical_page_no == 0) {
             err = os_file_read_func(type, node->handle, buf, offset, len, nullptr);
             if (err == DB_SUCCESS) {
               uint64_t p0_lsn = mach_read_from_8(static_cast<const byte*>(buf) + FIL_PAGE_LSN);
               ps_put_page(id, 0, p0_lsn ? p0_lsn : log_sys.get_lsn(), buf, len);
               ps_send_space_meta(id, size, false, node->name, p0_lsn ? p0_lsn : log_sys.get_lsn());
             }
           } else {
             memset(buf, 0, len);
           }
         }
         if (type.is_async()) {
           IORequest{bpage, type.slot, node, type.type}.read_complete(
             err == DB_SUCCESS ? 0 : EIO);
           return {err, node};
         }
         ```
2. В `fil_ibd_create()` (после успешного создания файла, около строки ~2140), `fil_space_extend_must_retry()` (после обновления `space->size`, около строки ~644), `fil_space_t::rename()` (после переименования `chain.start->name`, около строки ~1908 и ~1960) и `fil_delete_tablespace()` (около строки ~2180):
   - Если `ps_is_enabled() && !space->is_temporary()`, вызывай `ps_send_space_meta(space->id, space->size, is_deleted, node->name, log_sys.get_lsn());`.

### 5. Перехват чтения страницы 0 и Sparse-расширение файлов (`os/os0file.cc`, `fsp/fsp0file.cc`, `srv/srv0start.cc`)
1. В `os_file_set_size()` (`storage/innobase/os/os0file.cc`, строка ~1544):
   - Подключи `#include "ps0client.h"`.
   - В начале `os_file_set_size(const char *name, os_file_t file, os_offset_t size, bool is_sparse)`:
     если `ps_is_enabled() && !strstr(name, "ib_logfile")`, сразу выполняй:
     ```cpp
     return !ftruncate(file, size);
     ```
     Это гарантирует, что `ibdata1`, `undo*` и `*.ibd` создаются и расширяются мгновенно как sparse-файлы (0 физических блоков на диске).
2. В `fil_node_t::read_page0()` (`storage/innobase/os/os0file.cc`, строка ~3638):
   - Если `ps_is_enabled() && !space->is_temporary()`:
     сначала запрашивай `ps_get_page(space->id, 0, srv_read_lsn, apage, psize, &found)`.
     Если `err == DB_SUCCESS && found`, используй полученные байты `apage` (и запиши их в `handle` по смещению `0`, чтобы локальный stub-заголовок был синхронен). Если `!found`, читай через `os_file_read(IORequestRead, handle, apage, 0, psize, nullptr)` и при успехе отправляй в Pageserver через `ps_put_page` и `ps_send_space_meta`.
3. В `Datafile::validate_to_dd(uint32_t space_id, uint32_t flags)` (`storage/innobase/fsp/fsp0file.cc`, строка ~358) и `Datafile::read_first_page()` (строка ~307):
   - В `Datafile::validate_to_dd` перед вызовом `validate_first_page(m_first_page)` установи `if (!m_space_id) m_space_id = space_id;`.
   - В `Datafile::read_first_page()`: если `ps_is_enabled() && m_space_id != UINT32_MAX`, попробуй сначала получить страницу 0 из `ps_get_page(m_space_id, 0, srv_read_lsn, m_first_page, srv_page_size, &found)`; если `found`, запиши её также в `m_handle` по смещению 0 и переходи к `read_first_page_flags(m_first_page)`.

---

## Верификация
```bash
1. Инкрементальная компиляция InnoDB -> verify:
   cmake --build /git/BuildOf_mdb-13 --target innobase -j$(nproc)
2. Финальная линковка mariadbd -> verify:
   cmake --build /git/BuildOf_mdb-13 --target mariadbd -j$(nproc)
3. Проверка регистрации параметров -> verify:
   /git/BuildOf_mdb-13/sql/mariadbd --no-defaults --help --verbose | grep -E "innodb-(pageserver-socket|timeline-id|read-lsn)"
```
