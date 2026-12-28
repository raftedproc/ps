# Workflow 3: Оркестрация Aurora-режима в `branchctl` и сквозной E2E-тест (`tests/aurora.rs`)

## Цель
Добавить в `branchctl` (`/git/mariadb-branching`) поддержку мгновенного онлайн-ветвления без паузы на источнике (`0 мс` без `BACKUP STAGE`), команду запуска Read-Only реплик на той же ветке (`branchctl replica create`) и проверить всю систему сквозным интеграционным тестом `tests/aurora.rs`.

---

## Шаг 1. Доработка `branchctl` (`src/main.rs`, `src/server.rs`, `src/storage.rs`)

1. **Мгновенное создание веток без `BACKUP STAGE` в режиме Aurora**:
   - Так как `mariadbd` в режиме Aurora отправляет каждый коммит (`mtr_t`) синхронно в `mdb_pageserver`, в `snapshot` и `branch create` больше не нужно открывать SQL-соединение к источнику и выполнять `BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT; SET GLOBAL innodb_adaptive_flushing...`:
   - `branchctl` напрямую вызывает `PS_OP_TIMELINE_INFO` и `PS_OP_BRANCH_CREATE(src_tl, dst_tl, target_lsn)` в `mdb_pageserver`, материализует `.frm` через `PS_OP_LIST_FRMS(dst_tl, target_lsn)` и sparse-заглушки через `PS_OP_LIST_SPACES(dst_tl, target_lsn)`.
2. **Подкоманда `branchctl replica create <REPLICA_NAME> --of <PRIMARY_NAME>`**:
   - Создаёт директорию инстанса, использующую **тот же самый `timeline_id`**, что и `<PRIMARY_NAME>`.
   - Генерирует `server.cnf` с параметрами:
     ```ini
     innodb_read_only=1
     innodb_pageserver_socket=/path/to/ps.sock
     innodb_timeline_id=<same_timeline_id>
     innodb_pageserver_aurora=1
     innodb_pageserver_replica=1
     ```
   - Запускает процесс `mariadbd` реплики и проверяет его готовность.

---

## Шаг 2. Сквозной приёмочный тест `tests/aurora.rs`

Реализовать интеграционный тест `tests/aurora.rs`, проверяющий все 5 ключевых свойств архитектуры AWS Aurora MySQL:

1. **Тест 1 — Redo-Only Shipping (отсутствие сброса 16 КБ страниц с Compute)**:
   - Вставить и обновить 1 000 строк на `main`; убедиться по метрикам `mdb_pageserver`, что страницы реконструируются из `PS_OP_PUT_REDO`, а локальные `.ibd` остаются sparse-заглушками по 16 КБ.
2. **Тест 2 — Aurora Read Replica на том же `timeline_id`**:
   - Запустить `branchctl replica create ro1 --of main`.
   - Выполнить серию `INSERT` / `UPDATE` / `DELETE` на `main` и убедиться, что `ro1` без репликации binlog видит все закоммиченные изменения через миллисекунды, но не видит незакоммиченные транзакции `main` (изоляция `ReadView`).
3. **Тест 3 — Мгновенное онлайн-ветвление без `BACKUP STAGE` под активной пишущей нагрузкой**:
   - Открыть на `main` пишущую транзакцию (вставить строки без `COMMIT`), параллельно создать ветку `branchctl branch create b_live --from main`.
   - Убедиться, что `main` не блокировался, а на `b_live` незакоммиченная транзакция автоматически откатилась по Undo из `mdb_pageserver`.
4. **Тест 4 — По-транзакционный PITR (`--lsn`)**:
   - Зафиксировать `lsn_before` после транзакции $T_1$, выполнить $T_2$ (`DELETE` / `DROP TABLE`), создать ветку `b_pitr` с `--lsn <lsn_before>` и проверить полное восстановление данных $T_1$.
5. **Тест 5 — Мгновенный Crash Recovery (`SIGKILL` Primary)**:
   - Выполнить `kill -9` процесса `mariadbd` на `main` сразу после `COMMIT`, перезапустить `main` и убедиться, что все закоммиченные данные на месте без долгого сканирования `ib_logfile0`.

---

## Критерий верификации
```bash
export PATH="/root/.cargo/bin:$PATH"
RUSTFLAGS='-D warnings' cargo test --locked
cargo test --locked --test aurora -- --ignored --nocapture
```
