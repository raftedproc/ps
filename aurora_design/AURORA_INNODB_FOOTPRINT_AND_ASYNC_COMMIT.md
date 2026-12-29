# Масштаб изменений в InnoDB и анализ Asynchronous Commit vs Group Commit

## 1. Насколько изменился код движка InnoDB (`5ca1c2ade07..5a1ebf578d4`)

Вся функциональность Pageserver (MVP-1, MVP-2 и Aurora MVP-3) в ветке `branching-pageserver-13.2` (`drrtuy/bp-13.2`) потребовала минимального и строго изолированного вмешательства в существующий код InnoDB (9 коммитов):

* **Суммарно по `storage/innobase/`**: затронуто **17 файлов** (`+1 602` строк, `-19` строк).
* Из них **80% кода (`1 278` строк)** вынесено в **3 новых автономных файла** клиента и протокола, не затрагивающих существующие исходники InnoDB:
  * `storage/innobase/include/pageserver_protocol.h` — `124` строки (бинарный wire-протокол C ABI);
  * `storage/innobase/include/ps0client.h` — `68` строк (интерфейс клиента);
  * `storage/innobase/os/ps0client.cc` — `1 086` строк (64-шардовый буфер, генератор физических диффов, Unix-сокет клиент, поллинг Read Replica).
* **В существующих файлах самого движка InnoDB**: затронуто **14 файлов**, всего **`+324` добавленных и `-19` изменённых строк** (около **`0.1%`** объёма InnoDB), и все перехваты отключены (`if (ps_is_enabled())`), когда `--innodb-pageserver-socket` не задан:

| Подсистема InnoDB | Файлы | Изменения (`+ / -`) | Что именно перехватывается |
|---|---|---:|---|
| **Страничный ввод-вывод и метаданные `.ibd`** | `fil/fil0fil.cc`, `os/os0file.cc`, `fsp/fsp0file.cc`, `fsp/fsp0sysspace.cc` | `+148 / -8` | Чтение страниц `> 0` через `ps_get_page`, Virtual Clean Release, `ftruncate` sparse-заглушек, синхронизация `PS_OP_SPACE_META` при `create`/`extend`/`rename`/`drop` |
| **Системные переменные и версионирование `.frm` на DDL** | `handler/ha_innodb.cc`, `srv/srv0srv.cc`, `CMakeLists.txt` | `+94 / -2` | 6 переменных `--innodb-pageserver-*`, отправка `.frm` при `CREATE`/`ALTER`/`RENAME`/`DROP TABLE` |
| **Перехват модификаций страниц (`mtr_t`) и буферный пул** | `mtr/mtr0mtr.cc`, `buf/buf0flu.cc` | `+34 / -3` | Регистрация грязных страниц в `mtr_t::commit_log` и `release_unlogged`, отключение Doublewrite и лишнего пересчёта `CRC32C` при Virtual Clean Release |
| **Журнал Redo и быстрый старт/Shutdown** | `log/log0log.cc`, `log/log0recv.cc`, `srv/srv0start.cc` | `+21 / -4` | Пропуск `O_DIRECT` записи в локальный `ib_logfile0` в режиме Aurora, старт по `ps_get_timeline_lsn()`, финальный сброс на Shutdown |
| **Транзакции и MVCC `ReadView` для Read Replica** | `read/read0read.cc`, `trx/trx0trx.cc` | `+27 / -2` | Уведомление `ps_notify_commit`, синхронизация `ReadView` на Read Replica и удержание `clone_oldest_view` от `trx_purge` |

---

## 2. Асинхронный коммит с возвратом потока в `thread_pool` (как в AWS Aurora) vs Group Commit

### 2.1. Что уже реализовано в ядре MariaDB 13.2 (`/git/mdb-13`)

1. **Все транзакционные блокировки (`row locks`) уже отпускаются ДО ожидания коммита**:
   * В `storage/innobase/trx/trx0trx.cc:1738-1746` (`trx_t::commit_in_memory`) вызов `release_locks()` (строка 1739) выполняется **строго до** `ps_notify_commit(commit_lsn)` и `trx_flush_log_if_needed()` (строки 1745 и 1769). Ни одна строка в B-дереве не удерживается заблокированной на время ожидания ответа от `mdb_pageserver`.
2. **Инфраструктура асинхронного коммита с возвратом потока в пул уже встроена в MariaDB 13.2**:
   * В `storage/innobase/trx/trx0trx.cc:1546-1553` и `sql/sql_class.cc:5718-5754` реализованы `thd_increment_pending_ops(thd)` и колбэк завершения `thd_decrement_pending_ops(thd)`.
   * В `sql/sql_parse.cc:2378-2383` и `sql/threadpool_common.cc:252-264`: если включён `thread_handling=pool-of-threads` и `thd->async_state.pending_ops() > 0`, то `dispatch_command()` перед отправкой `OK`-пакета клиенту возвращает `DISPATCH_COMMAND_WOULDBLOCK`, паркует `THD` (`try_suspend()`) и **немедленно возвращает рабочий поток ОС в `thread_pool`** для обслуживания других клиентских соединений. Когда фоновый сброс лога вызывает `thd_decrement_pending_ops(thd)`, `thd_resume(thd)` досылает `OK`-пакет в клиентский сокет.
   * В режиме по умолчанию `thread_handling=one-thread-per-connection` поток дожидается обнуления `pending_ops` непосредственно перед сбросом сетевого буфера в `net_flush()` (`sql/net_serv.cc:649-650`).

### 2.2. Когда Group Commit полностью закрывает вопрос, а когда нужен Async Commit (`pending_ops` + `pool-of-threads`)

| Сценарий | Достаточно ли Group Commit? | Техническое обоснование |
|---|---|---|
| **1. Локальный стенд (`sysbench`, 16–64 клиентских потоков, локальный Unix-сокет, `one-thread-per-connection`)** | **Да, полностью закрывает** | У каждого из 16 клиентских соединений свой выделенный поток (`one_connection`), а других ожидающих соединений (17..1000) нет. Даже если освободить поток на время коммита, ему некого обслуживать, пока его собственный клиент ждёт `OK`-пакет, чтобы прислать следующий запрос. Строковые локи уже сняты на строке `trx0trx.cc:1739`. |
| **2. Сетевой `mdb_pageserver` / межзонный кворум (`RTT = 0.5–2 мс`) + тысячи соединений (`500–5 000` клиентов) + `thread_handling=pool-of-threads`** | **Нет, нужен Async Commit через `thd_increment_pending_ops`** | При сетевом RTT `1 мс` и пуле из `32` рабочих потоков синхронный Group Commit усыпит все `32` потока пула на `1 мс` ожидания сети, ограничив узел потолком $32 / 1\text{ мс}$ и оставив CPU простаивать, пока остальные 900 клиентов ждут свободный поток пула для выполнения `SELECT`. |

### 2.3. Резюме

* **Для локального `sysbench` (`16` потоков, `one-thread-per-connection`)** переход на асинхронный возврат в `thread_pool` дополнительного прироста не даёт, так как строковые локи уже освобождены в `trx0trx.cc:1739`, а свободных клиентских сессий сверх 16 потоков нет.
* **Для сетевого/кворумного развёртывания с сотнями и тысячами соединений (`--thread-handling=pool-of-threads`)** подключение `g_bg_flusher` в `ps0client.cc` к штатным `thd_increment_pending_ops(thd)` / `thd_decrement_pending_ops(thd)` из `sql/sql_class.cc:5718` (~25 строк кода) позволяет переиспользовать уже существующий в MariaDB 13.2 механизм `DISPATCH_COMMAND_WOULDBLOCK` без переписывания планировщика потоков.
