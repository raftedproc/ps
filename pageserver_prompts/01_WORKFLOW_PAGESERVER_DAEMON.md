# Workflow 1: Демон `mdb_pageserver` на Rust в `/git/mariadb-branching` + протокол (0 сборок `mariadbd`)

## Роль и цель
Реализуй:
1. Заголовок бинарного протокола для InnoDB: `/git/mdb-13/storage/innobase/include/pageserver_protocol.h`.
2. Общий модуль протокола и клиента на Rust: `/git/mariadb-branching/src/protocol.rs`.
3. Бинарник демона `mdb_pageserver` на Rust: `/git/mariadb-branching/src/pageserver.rs` (добавив `[[bin]] name = "mdb_pageserver"` в `/git/mariadb-branching/Cargo.toml`) вместе с полным набором модульных тестов.

Этот Workflow полностью независим от сборки `mariadbd`, использует только уже зафиксированные в `/git/mariadb-branching/Cargo.lock` зависимости (`anyhow`, `clap`, `libc`, `serde`, `serde_json` + стандартную библиотеку `std::os::unix::net::UnixListener`) и собирается за ~1 секунду через `cargo test --locked`.

## Правила выполнения
1. **Не добавляй новых крейтов в `Cargo.toml`**: работай строго с существующим `Cargo.lock` (`--locked`), чтобы сборка работала оффлайн и мгновенно.
2. **Не запускай `cmake` или сборку `/git/BuildOf_mdb-13`**.
3. **Не ломай существующий `branchctl`**: все существующие unit-тесты в `src/main.rs` и `src/storage.rs` должны продолжать проходить без предупреждений (`RUSTFLAGS='-D warnings' cargo test --locked`).

---

## Спецификация реализации

### Шаг 1. C++ заголовок (`/git/mdb-13/storage/innobase/include/pageserver_protocol.h`)
Создай заголовок со структурами `PsRequestHeader`, `PsResponseHeader`, `PsSpaceMetaPayload`, `PsSpaceListEntry` и перечислениями `PsOpCode`, `PsStatus` в точном соответствии с `00_OVERVIEW_AND_PROTOCOL.md`.

### Шаг 2. Rust-модуль протокола и клиента (`/git/mariadb-branching/src/protocol.rs`)
Реализуй сериализацию/десериализацию (little-endian, идентично `#pragma pack(push, 1)` на x86_64/aarch64) для:
- `PsOpCode`, `PsStatus`
- `PsRequestHeader` (40 байт: `magic: u32`, `op: u8`, `reserved: [u8; 3]`, `timeline_id: u64`, `dst_timeline_id: u64`, `space_id: u32`, `page_no: u32`, `lsn: u64`, `payload_len: u32`)
- `PsResponseHeader` (20 байт: `magic: u32`, `status: u8`, `reserved: [u8; 3]`, `lsn: u64`, `payload_len: u32`)
- `PsSpaceMetaPayload` (265 байт: `space_id: u32`, `size_in_pages: u32`, `deleted: u8`, `rel_path: [u8; 256]`)
- `PsSpaceListEntry` (276 байт: `space_id: u32`, `size_in_pages: u32`, `page0_lsn: u64`, `page0_len: u32`, `rel_path: [u8; 256]`)
- Клиентские функции поверх `std::os::unix::net::UnixStream` (которые будут использоваться и в тестах Workflow 1, и в `branchctl` в Workflow 3):
  - `pub fn ping(socket: &Path) -> Result<()>`
  - `pub fn put_page(socket: &Path, timeline_id: u64, space_id: u32, page_no: u32, lsn: u64, page: &[u8]) -> Result<u64>`
  - `pub fn get_page(socket: &Path, timeline_id: u64, space_id: u32, page_no: u32, req_lsn: u64) -> Result<Option<(u64, Vec<u8>)>>`
  - `pub fn send_space_meta(socket: &Path, timeline_id: u64, space_id: u32, size_in_pages: u32, deleted: bool, rel_path: &str, lsn: u64) -> Result<u64>`
  - `pub fn branch_create(socket: &Path, src_timeline_id: u64, dst_timeline_id: u64, req_lsn: u64) -> Result<u64>`
  - `pub fn timeline_info(socket: &Path, timeline_id: u64) -> Result<u64>`
  - `pub fn list_spaces(socket: &Path, timeline_id: u64, req_lsn: u64) -> Result<Vec<SpaceSnapshot>>`

### Шаг 3. Демон Pageserver (`/git/mariadb-branching/src/pageserver.rs`)
Добавь в `/git/mariadb-branching/Cargo.toml`:
```toml
[[bin]]
name = "mdb_pageserver"
path = "src/pageserver.rs"
```
Реализуй `mdb_pageserver`:
1. **CLI аргументы (`clap::Parser`)**:
   ```bash
   mdb_pageserver --socket <path> --data-dir <path> [--user <service_user>]
   ```
   Если передан `--user` (и текущий процесс запущен от `root`), после создания каталогов и сокета устанавливай владельца сокета и каталога (`chown`) или сбрасывай привилегии до указанного пользователя, чтобы непривилегированный `mariadbd` (работающий от `mysql`) имел права подключаться к `ps.sock`.
2. **Структура данных (`RwLock<PageStore>`)**:
   - `Timeline`:
     - `timeline_id: u64`
     - `ancestor_timeline_id: u64` (`0` для корневого таймлайна `1`)
     - `ancestor_lsn: u64`
     - `max_lsn: u64`
     - `retain_lsns: Vec<u64>`
     - `pages: BTreeMap<(u32, u32), BTreeMap<u64, Vec<u8>>>`
     - `space_meta: BTreeMap<u32, BTreeMap<u64, SpaceMetaRecord>>`
   - При старте на пустом `--data-dir` автоматически инициализируется таймлайн `1` (`ancestor_timeline_id = 0, ancestor_lsn = 0, max_lsn = 1`).
3. **Персистентность (`<data-dir>/pageserver.wal`)**:
   - Каждая мутирующая операция (`PS_OP_PUT_PAGE`, `PS_OP_BRANCH_CREATE`, `PS_OP_SPACE_META`) дописывает бинарную запись в `pageserver.wal` и вызывает `sync_data()`.
   - При старте `mdb_pageserver` вычитывает `pageserver.wal` и полностью восстанавливает состояние `PageStore`.
   - При получении `SIGTERM`/`SIGINT` корректно завершает цикл `accept` и удаляет сокет-файл.
4. **Логика обработки команд (по 1 `std::thread::spawn` на каждое входящее `UnixStream` соединение, с циклом чтения запросов до EOF)**:
   - `PS_OP_GET_PAGE`:
     Начинает с `cur_tl = req.timeline_id`, `upper_lsn = req.lsn`.
     Ищет в `cur_tl.pages[(space_id, page_no)]` запись с наибольшим `lsn <= upper_lsn` (`range(..=upper_lsn).next_back()`).
     Если не найдено и `cur_tl.ancestor_timeline_id != 0` — понижает `upper_lsn = upper_lsn.min(cur_tl.ancestor_lsn)` и переходит к `cur_tl.ancestor_timeline_id`.
   - `PS_OP_PUT_PAGE`:
     Вычисляет `eff_lsn = if req.lsn == 0 { tl.max_lsn.max(1) } else { req.lsn }`, обновляет `tl.max_lsn = tl.max_lsn.max(eff_lsn)`, сохраняет версию страницы и при необходимости увеличивает `size_in_pages` в `space_meta` до `page_no + 1`.
   - `PS_OP_SPACE_META`:
     Сохраняет метаданные `(space_id, size_in_pages, deleted, rel_path)` на `eff_lsn`.
   - `PS_OP_BRANCH_CREATE`:
     Создаёт `dst_timeline_id` за O(1) с `ancestor_timeline_id = req.timeline_id`, `ancestor_lsn = branch_lsn`, `max_lsn = branch_lsn` и добавляет `branch_lsn` в `src_tl.retain_lsns`.
   - `PS_OP_LIST_SPACES`:
     Обходит цепочку предков от `req.timeline_id` с занижением `upper_lsn = upper_lsn.min(ancestor_lsn)`, собирая для каждого `space_id`:
     - последнее состояние `SpaceMetaRecord` на `<= upper_lsn`,
     - максимальный `page_no + 1` среди всех страниц этого `space_id` на `<= upper_lsn`,
     - актуальную страницу `page_no = 0` на `<= upper_lsn`.
     Исключает `space_id` с `deleted == true` и возвращает массив `PsSpaceListEntry + page0_bytes`.

### Шаг 4. Модульные тесты в `src/pageserver.rs`
Напиши `#[cfg(test)] mod tests`, проверяющие:
1. Размеры заголовков протокола (`size_of::<PsRequestHeader>() == 40`, `size_of::<PsResponseHeader>() == 20`, `size_of::<PsSpaceMetaPayload>() == 265`, `size_of::<PsSpaceListEntry>() == 276`).
2. Запись страниц на `timeline=1` с LSN `100` и `200`, регистрацию `space_meta` (`./test/items.ibd`).
3. Создание ветки `timeline=2` на LSN `100` и `timeline=3` на LSN `200`.
4. Запись в `timeline=1` на LSN `300`: проверка, что `timeline=2` видит версию `100`, `timeline=3` видит `200`, `timeline=1` видит `300`.
5. Независимую перезапись в `timeline=2` на LSN `250` и каскадное ветвление `timeline=4` от `timeline=2`.
6. Удаление таблицы (`deleted = true`) в одной ветке и проверку `list_spaces` в обеих ветках.
7. Перезапуск `mdb_pageserver` на том же `--data-dir` и проверку полного восстановления из `pageserver.wal`.

---

## Верификация
```bash
1. Компиляция и запуск всех unit-тестов без предупреждений -> verify:
   cd /git/mariadb-branching && RUSTFLAGS='-D warnings' cargo test --locked
```
