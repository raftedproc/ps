# Workflow 3: Интеграция Pageserver в Rust `branchctl` (`/git/mariadb-branching`) и E2E-тесты

## Роль и цель
Доработай существующий Rust-оркестратор `branchctl` в `/git/mariadb-branching/src/{main.rs,server.rs,storage.rs}` для поддержки режима `--pageserver` поверх `mdb_pageserver` и модифицированного `/git/BuildOf_mdb-13/sql/mariadbd`, и добавь интеграционный тест `/git/mariadb-branching/tests/pageserver.rs`.

## Правила выполнения
1. **0 сборок C++**: не запускай `cmake` или пересборку `/git/BuildOf_mdb-13`. Используй готовые бинарники из `/git/BuildOf_mdb-13`:
   - `--server /git/BuildOf_mdb-13/sql/mariadbd`
   - `--install-db /git/BuildOf_mdb-13/scripts/mariadb-install-db`
   - `--client /git/BuildOf_mdb-13/client/mariadb` (или `/usr/bin/mariadb`)
2. **Не ломай существующий Btrfs-режим**:
   - Существующие команды и тесты (`tests/cli.rs`, `tests/offline.rs`, `tests/online.rs`) должны продолжать работать без изменений, когда флаг `--pageserver` не передан.
   - Не добавляй новых внешних зависимостей в `Cargo.toml` — используй существующий `Cargo.lock` (`cargo test --locked`).
3. **Переиспользуй готовую инфраструктуру `src/server.rs` и `src/main.rs`**:
   - Используй уже реализованные `server::BackupLock`, `server::Process`, `server::Identity`, `server::is_alive`, `server::wait_ready`, `server::sql` и атомарное сохранение `state.json`.

---

## Спецификация изменений в `/git/mariadb-branching`

### 1. Расширение `src/main.rs` и `state.json`
1. В `Action::Init` добавь опцию:
   ```rust
   #[arg(long, help = "Use InnoDB Pageserver backend instead of loop-backed Btrfs")]
   pageserver: bool,
   #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u64).range(1024..=1048576))]
   size_mib: u64,
   ```
   (При этом если `--pageserver` не указан и `--size-mib` не передан явно в CLI, сохрани проверку обязательности `--size-mib` для Btrfs-режима, чтобы тест `cli_requires_explicit_image_size` в `src/main.rs` и `tests/cli.rs` проходил как раньше!).
2. В структуру `Lab` добавь `#[serde(default)]` поля для обратной совместимости:
   - `backend: String` (`"btrfs"` по умолчанию или `"pageserver"`)
   - `pageserver_process: Option<Process>`
   - `next_timeline_id: u64` (начинается с `2`, так как `main` получает `1`)
3. В структуру `Instance` добавь:
   - `#[serde(default)] timeline_id: Option<u64>`
4. В структуру `Snapshot` добавь:
   - `#[serde(default)] timeline_id: Option<u64>`
   - `#[serde(default)] branch_lsn: Option<u64>`

### 2. Поддержка параметров Pageserver в `src/server.rs`
1. Расширь генерацию `server.cnf` (`config()` / `configure()` / `verify_config()`):
   - Если для экземпляра задан Pageserver (`ps_socket: Option<&Path>, timeline_id: Option<u64>`), добавляй в `[mariadbd]` секцию `server.cnf`:
     ```ini
     innodb-pageserver-socket="<ps_socket>"
     innodb-timeline-id=<timeline_id>
     ```
2. В `server::initialize()`:
   - Если скрипт `install_db` находится в дереве сборки `/git/BuildOf_mdb-13/scripts/mariadb-install-db`, автоматически передавай `--srcdir=/git/mdb-13` и `--builddir=/git/BuildOf_mdb-13` (определяя их по наличию `CMakeCache.txt` в родителе `bins.server`), а также `--innodb-pageserver-socket=<ps_socket>` и `--innodb-timeline-id=<timeline_id>`.
3. Добавь в `src/server.rs` функцию `pub fn flush_innodb_dirty_pages(bins: &Binaries, runtime: &Path, identity: &Identity)`:
   - Выполняет:
     `SET GLOBAL innodb_max_dirty_pages_pct_lwm = 0; SET GLOBAL innodb_max_dirty_pages_pct = 0;`
   - В цикле с таймаутом 15 секунд опрашивает:
     `SELECT VARIABLE_VALUE FROM information_schema.GLOBAL_STATUS WHERE VARIABLE_NAME = 'Innodb_buffer_pool_pages_dirty'`
     пока значение не станет `0` (чтобы гарантировать, что все грязные страницы буферного пула сброшены в `mdb_pageserver`), после чего возвращает `innodb_max_dirty_pages_pct = 90`.

### 3. Жизненный цикл лаборатории в режиме `--pageserver` (`src/main.rs`, `src/storage.rs`)
1. **`init --pageserver`**:
   - Не требует `mkfs.btrfs`, `losetup`, `mount` или `disk.img`.
   - Создаёт `<root>/run`, `<root>/fs/instances/main`, `<root>/fs/snapshots`, `<root>/ps_data`.
   - Запускает бинарник `mdb_pageserver --socket <root>/run/ps.sock --data-dir <root>/ps_data --user <user>`, проверяет `protocol::ping(&ps_socket)` и сохраняет `pageserver_process: Some(Process)` в `state.json`.
   - Инициализирует и запускает `main` с `timeline_id = 1`, создаёт `branchctl_meta.identity`, вызывает `flush_innodb_dirty_pages`.
2. **`capture` (offline и `--online`) в режиме `pageserver`**:
   - Выделяет `snap_timeline_id = self.next_timeline_id; self.next_timeline_id += 1;`.
   - **Если `online`**:
     - Вызывает `server::flush_innodb_dirty_pages(...)` на источнике.
     - Захватывает `let mut guard = server::BackupLock::acquire(...)` (`BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT;`).
     - Внутри удержания `BackupLock` повторно дожидается `Innodb_buffer_pool_pages_dirty == 0`.
     - Вызывает `let branch_lsn = protocol::branch_create(&ps_socket, src_timeline_id, snap_timeline_id, 0)?;`.
     - Копирует в `<root>/fs/snapshots/<snap_name>` только тонкие не-InnoDB файлы из `<root>/fs/instances/<source>` (каталоги схем с `*.frm`, `*.opt`, `*.par`, системные таблицы `mysql/`, `performance_schema/`, `ib_logfile0`), пропуская `ibdata1`, `undo*` и `*/*.ibd`.
     - Материализует sparse-заглушки InnoDB табличных пространств в `<root>/fs/snapshots/<snap_name>` через `protocol::list_spaces(&ps_socket, snap_timeline_id, branch_lsn)`:
       - для каждого возвращённого `SpaceSnapshot` создаёт файл по `rel_path`, записывает `page0` по смещению `0`, вызывает `ftruncate(fd, size_bytes)` (для `ibdata1` не менее `12 * 1024 * 1024` байт) и выставляет владельца `identity.uid:identity.gid`.
     - Освобождает `guard.release()?`.
   - **Если offline**:
     - Останавливает источник (если запущен), вызывает `protocol::branch_create`, формирует тонкий каталог снапшота + sparse-заглушки из `list_spaces` и перезапускает источник.
3. **`branch create <name> --from <source> [--online]` в режиме `pageserver`**:
   - Создаёт снапшот `capture(&snapshot_name, source, online)?`.
   - Выделяет `branch_timeline_id = self.next_timeline_id; self.next_timeline_id += 1;`.
   - Вызывает `protocol::branch_create(&ps_socket, snap_timeline_id, branch_timeline_id, 0)?`.
   - Копирует тонкий каталог `<root>/fs/snapshots/<snapshot_name>` в `<root>/fs/instances/<name>` (сохраняя sparse-свойство файлов `.ibd`/`ibdata1`: создавая новые файлы, записывая только страницу 0 и вызывая `ftruncate`).
   - Конфигурирует `server.cnf` с `innodb-timeline-id=<branch_timeline_id>` и запускает `mariadbd` для ветки `<name>`.

### 4. Интеграционный тест (`/git/mariadb-branching/tests/pageserver.rs`)
Создай интеграционный тест `tests/pageserver.rs` (по аналогии с `tests/online.rs`, помеченный `#[ignore]` для запуска с root и реальным `/git/BuildOf_mdb-13/sql/mariadbd`), который проверяет:
1. **Инициализацию и физическую разреженность `.ibd`**:
   - `branchctl --root <lab> init --pageserver --server /git/BuildOf_mdb-13/sql/mariadbd --install-db /git/BuildOf_mdb-13/scripts/mariadb-install-db --client /git/BuildOf_mdb-13/client/mariadb`
   - Создание таблицы `demo.items` и вставку 2000 строк.
   - После сброса буферного пула проверяет через `std::os::unix::fs::MetadataExt`, что у `<lab>/fs/instances/main/demo/items.ibd` логический размер `meta.size() >= 6 * 16384`, а физически занятые блоки на диске `meta.blocks() * 512 <= 65536` (только страница 0).
2. **Онлайн-ветвление под открытой незакоммиченной транзакцией (`trx_rollback_recovered`)**:
   - Открывает клиентскую сессию на `main`: `BEGIN; INSERT INTO demo.items VALUES (99999, 'uncommitted-row', 999);` (без `COMMIT`).
   - Выполняет `branchctl --root <lab> branch create a --from main --online`.
   - В исходной сессии на `main` выполняет `COMMIT`.
   - Проверяет, что в `main` строка `99999` **присутствует**, а в ветке `a` после старта и crash recovery строка `99999` **откатана и отсутствует**, при этом PID и `start_ticks` у `main` не изменились.
3. **Независимые DML/DDL и каскадное ветвление (`main -> a -> grandchild`, `main -> b`)**:
   - В `main`, `a`, `b` и `grandchild` выполняются конфликтующие `INSERT`/`UPDATE`/`DELETE`/`ALTER TABLE`/`DROP TABLE`.
   - Проверяется полная изоляция данных и схем между всеми четырьмя экземплярами.
4. **Рестарт веток и вычитывание страниц из `mdb_pageserver`**:
   - `branchctl stop a` + `branchctl start a` и проверка сохранности всех строк ветки `a`.

---

## Верификация
```bash
1. Проверка unit и CLI тестов без предупреждений -> verify:
   cd /git/mariadb-branching && RUSTFLAGS='-D warnings' cargo test --locked
2. Запуск сквозного E2E теста с Pageserver и mariadbd -> verify:
   cd /git/mariadb-branching && cargo test --locked --test pageserver -- --ignored --nocapture
```
