# MVP-2 Workflow 3: PITR-ветвление на произвольный `--lsn` и Компакция в `branchctl`

## Цель
Расширь `branchctl` (`/git/mariadb-branching/src/{main.rs,storage.rs}`) поддержкой:
1. Создания снапшотов и веток на произвольный исторический LSN (`--lsn <u64>`).
2. Материализации версионированных `.frm` файлов на точку `branch_lsn` через `PS_OP_LIST_FRMS`.
3. Команды `branchctl --root <lab> compact` (вызывающей `PS_OP_COMPACT` на активных таймлайнах).
4. Экспорта текущего `max_lsn` каждого экземпляра в выводе `branchctl status`.
5. Расширения E2E-теста `tests/pageserver.rs` проверкой **Point-in-Time Branching через разрушающие DML и DDL (`DELETE`, `ALTER TABLE`, `DROP TABLE`)** и проверкой Delta-сжатия + Компакции.

## Спецификация изменений

### 1. CLI и `status` в `src/main.rs`
1. В `Action::Snapshot` и `BranchAction::Create` добавь:
   ```rust
   #[arg(long, help = "Branch/snapshot at a specific historical LSN (Pageserver backend only)")]
   lsn: Option<u64>,
   ```
   И новую подкоманду `Compact`.
2. В `Lab::status()`: если `self.pageserver`, для каждого экземпляра с `timeline_id` запрашивай `protocol::timeline_info(&self.ps_socket(), tl_id)` и добавляй поле `"max_lsn"` в JSON-объект экземпляра.
3. При `capture(name, source, online, target_lsn)`:
   - Если задан `target_lsn = Some(lsn)` в режиме `pageserver`, сбрось грязные страницы источника (если он запущен), вызови `protocol::branch_create(&ps_socket, src_tl, snap_tl, lsn)` и материализуй каталог снапшота на `branch_lsn = lsn` (включая `list_spaces(snap_tl, lsn)` и `list_frms(snap_tl, lsn)`).
4. В `storage::materialize_pageserver_dir()`:
   - Принимай `frms: &[crate::protocol::FrmSnapshot]`.
   - При копировании пользовательских баз данных (кроме системных `mysql`, `performance_schema`, `sys`, `branchctl_meta`), если `frms` не пуст, формируй пользовательские `.frm` файлы строго из `frms` на момент `branch_lsn`. Благодаря этому таблицы, удалённые через `DROP TABLE` после `branch_lsn`, восстанавливают свой `.frm` в исторической ветке, а таблицы, созданные после `branch_lsn`, не попадают в историческую ветку!

### 2. Сквозной E2E-тест в `tests/pageserver.rs`
Добавь в `pageserver_branching_acceptance` проверку:
1. После базового наполнения `demo.items` (2000 строк) вызови `SET GLOBAL innodb_log_checkpoint_now = ON` и прочитай `pitr_lsn = status["instances"]["main"]["max_lsn"]`.
2. После этого на `main` выполни разрушающие операции:
   - удали половину строк из `demo.items`,
   - создай таблицу `demo.ephemeral_tbl` и затем удали её или измени схему.
3. Создай историческую ветку:
   `branchctl --root <lab> branch create pitr --from main --online --lsn <pitr_lsn>`
4. Проверь, что в ветке `pitr` таблица `demo.items` содержит исходные 2000 строк до удаления, а в `main` — изменённое состояние.
5. Вызови `branchctl --root <lab> compact` и проверь, что все ветки (`main`, `a`, `b`, `grandchild`, `pitr`) продолжают корректно читать свои данные.

## Верификация
```bash
cd /git/mariadb-branching && RUSTFLAGS='-D warnings' cargo test --locked
cd /git/mariadb-branching && cargo test --locked --test pageserver -- --ignored --nocapture
```
