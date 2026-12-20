# Архитектурный план и общий контракт: InnoDB Pageserver & Branching (MVP-1)

Этот каталог содержит промпты для независимой разработки трёх компонентов **MVP-1 Pageserver и ветвления MariaDB 13.2 (`/git/mdb-13` + `/git/mariadb-branching`)**:

1. `01_WORKFLOW_PAGESERVER_DAEMON.md` — **Workflow 1**: Бинарник демона `mdb_pageserver` на Rust внутри `/git/mariadb-branching` (`src/protocol.rs`, `src/pageserver.rs`) + C++ заголовок `/git/mdb-13/storage/innobase/include/pageserver_protocol.h` + модульные Rust-тесты (0 сборок `mariadbd`, инкрементальная проверка `cargo test --locked --bin mdb_pageserver` за ~1 сек).
2. `02_WORKFLOW_INNODB_HOOKS.md` — **Workflow 2**: Подмена слоя получения/записи страниц непосредственно в `/git/mdb-13/storage/innobase` (использует уже собранное дерево `/git/BuildOf_mdb-13`, ровно 1 инкрементальная сборка `innobase` и 1 линковка `mariadbd`).
3. `03_WORKFLOW_BRANCHCTL_AND_E2E.md` — **Workflow 3**: Расширение существующего Rust-оркестратора `branchctl` в `/git/mariadb-branching/src/{main.rs,server.rs,storage.rs}` режимом `--pageserver` (переиспользует готовые `BackupLock` с `BACKUP STAGE`, контроль процессов по `start_ticks`, `Identity` и `state.json`) + интеграционный Rust-тест `tests/pageserver.rs` (0 сборок C++).

---

## Общий бинарный протокол (`pageserver_protocol.h` ↔ `src/protocol.rs`)

Демон `mdb_pageserver` (Rust), оркестратор `branchctl` (Rust) и движок InnoDB (C++ в `/git/mdb-13/storage/innobase`) взаимодействуют по Unix domain socket (`AF_UNIX`, `SOCK_STREAM`) с фиксированным little-endian бинарным форматом:

```c
// /git/mdb-13/storage/innobase/include/pageserver_protocol.h
#ifndef PAGESERVER_PROTOCOL_H
#define PAGESERVER_PROTOCOL_H

#include <stdint.h>

#define PS_MAGIC 0x4D444250U /* "MDBP" */
#define PS_MAX_PATH_LEN 256

enum PsOpCode : uint8_t {
  PS_OP_PING          = 1,
  PS_OP_GET_PAGE      = 2,
  PS_OP_PUT_PAGE      = 3,
  PS_OP_BRANCH_CREATE = 4,
  PS_OP_TIMELINE_INFO = 5,
  PS_OP_LIST_SPACES   = 6, /* возвращает список активных space_id + rel_path + size + page0 на заданном LSN */
  PS_OP_SPACE_META    = 7  /* регистрирует создание/расширение/удаление/переименование space_id на LSN */
};

enum PsStatus : uint8_t {
  PS_STATUS_OK        = 0,
  PS_STATUS_NOT_FOUND = 1,
  PS_STATUS_ERROR     = 2
};

#pragma pack(push, 1)
struct PsRequestHeader {
  uint32_t magic;           /* PS_MAGIC */
  uint8_t  op;              /* PsOpCode */
  uint8_t  reserved[3];
  uint64_t timeline_id;     /* текущий timeline_id (или src_timeline_id для PS_OP_BRANCH_CREATE) */
  uint64_t dst_timeline_id; /* используется только в PS_OP_BRANCH_CREATE */
  uint32_t space_id;
  uint32_t page_no;
  uint64_t lsn;             /* page_lsn при PUT, req_lsn при GET/LIST (UINT64_MAX = latest), branch_lsn при BRANCH (0 = latest) */
  uint32_t payload_len;     /* размер тела запроса после заголовка (при GET равен ожидаемому размеру страницы, прим. 16384, но байты за заголовком не следуют) */
};

struct PsResponseHeader {
  uint32_t magic;           /* PS_MAGIC */
  uint8_t  status;          /* PsStatus */
  uint8_t  reserved[3];
  uint64_t lsn;             /* найденный page_lsn, либо branch_lsn / max_lsn */
  uint32_t payload_len;     /* количество байт, следующих за заголовком ответа */
};

struct PsSpaceMetaPayload {
  uint32_t space_id;
  uint32_t size_in_pages;
  uint8_t  deleted;         /* 1 если tablespace удалён (DROP TABLE), иначе 0 */
  char     rel_path[PS_MAX_PATH_LEN]; /* относительный путь, например "./test/items.ibd" или "./ibdata1" */
};

struct PsSpaceListEntry {
  uint32_t space_id;
  uint32_t size_in_pages;   /* актуальный размер tablespace в страницах на момент req_lsn */
  uint64_t page0_lsn;       /* LSN возвращаемой страницы 0 */
  uint32_t page0_len;       /* размер страницы 0 в байтах (обычно 16384) */
  char     rel_path[PS_MAX_PATH_LEN];
  /* сразу за структурой следуют page0_len байт страницы 0 */
};
#pragma pack(pop)

#endif /* PAGESERVER_PROTOCOL_H */
```

---

## Ключевые архитектурные инварианты

1. **Sparse Stubs для локальных файлов данных (`ibdata1`, `undo*`, `*/*.ibd`)**:
   - На диске compute-узла файлы данных расширяются через `ftruncate(fd, size_bytes)` без физической записи нулевых блоков (`os_file_set_size` в `os/os0file.cc`).
   - В локальный файл физически пишется только страница `page_no == 0` (`FSP_HDR`, 16 КБ), чтобы `Datafile::read_first_page()` (`fsp/fsp0file.cc`) и `srv_undo_tablespace_open()` (`srv/srv0start.cc`) могли определить `FIL_PAGE_SPACE_ID` и флаги tablespace без изменения сигнатур открытия таблиц.
   - Все остальные страницы (`page_no > 0`) никогда не пишутся в локальные `.ibd` / `ibdata1` файлы — они отправляются в `mdb_pageserver` при сбросе из буферного пула и читаются из `mdb_pageserver` по `(timeline_id, space_id, page_no, read_lsn)`.
2. **Обход Doublewrite Buffer и учёт `MTR_LOG_NO_REDO`**:
   - При активном Pageserver doublewrite buffer в `buf_page_t::flush()` (`buf/buf0flu.cc`) отключается.
   - При отправке страницы в Pageserver её LSN вычисляется как `std::max<uint64_t>(mach_read_from_8(buf + FIL_PAGE_LSN), log_sys.get_lsn())`, чтобы страницы, созданные в режиме `MTR_LOG_NO_REDO` (например, bulk B-tree load в `btr0bulk.cc`), всегда получали валидный монотонный LSN.
3. **Наследование страниц по цепочке предков (Copy-on-Write по LSN)**:
   - Ветвление `PS_OP_BRANCH_CREATE(src_tl, dst_tl, branch_lsn)` создаёт только метаданные `dst_tl -> {ancestor_id: src_tl, ancestor_lsn: branch_lsn}` за O(1) и регистрирует `branch_lsn` в `src_tl.retain_lsns`.
   - При `PS_OP_GET_PAGE(tl, space_id, page_no, req_lsn)` поиск идёт по версиям `<= req_lsn` в `tl`, а при отсутствии — рекурсивно поднимается к `ancestor_id` с занижением верхней границы: `req_lsn = std::min(req_lsn, ancestor_lsn)`.
4. **Переиспользование существующего Rust `branchctl` (`BackupLock`, `Process`, `Identity`)**:
   - Существующий Btrfs-режим в `/git/mariadb-branching` остаётся без регрессий (все тесты `cargo test --locked` продолжают проходить).
   - В режиме `--pageserver` `branchctl` использует уже реализованный `server::BackupLock::acquire` (`BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT; ... BACKUP STAGE END;`) + сброс буферного пула в Pageserver, вызывает `PS_OP_BRANCH_CREATE` и материализует sparse-файлы `.ibd`/`ibdata1` через `PS_OP_LIST_SPACES`.
