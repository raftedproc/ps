# Промпт: Генерация архитектурного дизайна MariaDB DSQL (Disaggregated Multi-Writer Serverless SQL + Branching)

## Роль и задача
Ты — главный системный архитектор распределённых СУБД. Разработай полный, технически строгий инженерный дизайн-документ **MariaDB DSQL** — дезагрегированной, горизонтально масштабируемой, multi-writer (Active-Active) СУБД на базе MariaDB, объединяющей:
1. **Архитектуру Amazon Aurora DSQL** (разделение на Stateless Query Processors, Sharded OCC Adjudicators, Distributed Journal и MVCC Storage + синхронизацию времени через ClockBound / PHC / Heartbeat с Future Stamping).
2. **Существующий слой хранения `/git/mdb-server/storage/orthus`** в качестве фундамента Query Processor (переиспользование `OrthusClient`, `MemBuffer`, `UnionIter`, `KeyTuple`, `ignite::binary_tuple`, `ScanLayout`, `ScanFilter`, `core/pushdown/`, `EXTRA_META`, `ChangesWatcher`, `CachedTables` и двухслойного `AUTO_INCREMENT`).
3. **Мгновенный Copy-on-Write Branching и Point-in-Time Recovery (из `/git/neon` и `/git/mariadb-branching`)** через иерархию таймлайнов `(timeline_id, ancestor_id, ancestor_ts)`.

Никаких выдуманных механизмов или замалчивания углов: каждый протокол должен иметь точные структуры данных, инварианты, алгоритмы на псевдокоде Rust/C++ и разбор отказов.

---

## Обязательная структура дизайн-документа (`MARIADB_DSQL_ARCHITECTURE_DESIGN.md`)

### 1. Цели, Не-цели и Ключевые архитектурные отличия от Neon и Orthus+GG9
- Почему Neon даёт только Single-Writer compute (привязка к страничному `buf_pool` и физическому WAL), а DSQL даёт Multi-Writer Stateless Compute.
- Какие 5 врождённых ограничений GridGain 9 в `/git/mdb-server/storage/orthus` устраняются заменой GG9 на DSQL-бэкенд:
  1. Уход от пессимистичных блокировок при чтениях и сканах в RW-транзакциях (`s >= k` больше не лочит хвост индекса, открытая RW-транзакция не вешает `CREATE INDEX`).
  2. Закрытие дыры Write Skew на `UNIQUE` вторичных индексах (`Architecture.md` §3.3).
  3. Уход от HASH-партицирования (`StreamOrder::None` / `GroupsUnordered`) к Range-партицированию (`StreamOrder::Total` везде, удаление `ShadowFilterIter` и `GroupWalk`).
  4. Атомарность DDL и записи в `EXTRA_META`.
  5. Добавление нативного Copy-on-Write ветвления (`timeline_id`) и чтения на произвольном историческом времени (`AS OF`).

### 2. Декомпозиция системы на 4 независимых слоя
Подробная ASCII-диаграмма и границы ответственности:
1. **Layer 1: Stateless Query Processors (QP)** — процессы `mariadbd` с плагином `ha_orthus` и новой реализацией `DsqlOrthusClient : public OrthusClient`.
2. **Layer 2: Range-Partitioned Adjudicators** — in-memory арбитры OCC-конфликтов, не хранящие саму базу данных (держат только скользящее окно `max_txn_lifetime`).
3. **Layer 3: Distributed Journal** — долговечный append-only лог закоммиченных батчей мутаций.
4. **Layer 4: Range-Partitioned MVCC Storage (Pageserver / Tuple Store)** — версионированное хранилище ключей и строк с поддержкой ветвления (`timeline_id`), `SafeTime` водяного знака и pushdown-вычислений.

### 3. Служба времени: Физические часы (`ClockBound` / `/dev/ptp*`), LAN-Heartbeat и `Future Stamping`
- Почему централизованный Timestamp Oracle (TSO / Sequencer) — узкое место на масштабе кластера.
- Как устроен гибридный модуль времени `BoundedClock` (`now() -> [earliest, latest]`, где $2\varepsilon = \text{latest} - \text{earliest}$):
  1. **Режим А (Cloud / Bare-Metal PTP)**: чтение `/dev/ptp_ena` (AWS), `/dev/ptp_hyperv` (Azure), `/dev/ptp_kvm` (GCP) через `chronyd` + shared memory `ClockBound` ($\varepsilon \approx 20\text{–}200\text{ мкс}$).
  2. **Режим Б (Container / No-PTP Fallback)**: встроенный программный Heartbeat по 4 монотонным меткам $(t_1, T_2, T_3, t_4)$ с фильтром минимального RTT на окне $W=16$ и учётом дрейфа кварца $\rho = 100\text{ ppm}$:
     $$\varepsilon(t) = \min_{k \in [1..W]}\left(\frac{\text{rtt}_k}{2} + \rho(t - t_k)\right)$$
- **Алгоритм `Future Stamping` + `Commit-Wait` в Adjudicator'е**:
  - Выбор $\tau_{\text{read}}$ на QP без координации.
  - Вычисление $\tau_{\text{commit}} = \max_i(t_{\text{latest}, i}) + \Delta_{\text{apply}}$.
  - Удержание `COMMIT OK` до `clock.earliest() > commit_ts`. Математическое доказательство, почему это одновременно исключает ложные конфликты из-за рассинхрона часов и избавляет читателей от ожидания репликации.
- Работа между регионами облаков (Geo-Partitioning через `ZoneDesc`, локальные чтения за 1 мс и физический предел WAN RTT для глобальных записей).

### 4. Пространство ключей, Range-партицирование и отказ от Hash-партицирования
- Формат `StorageKey = (timeline_id, table_id, index_id, key_bytes)` (совместимый с `orthus::KeyTuple`):
  - `index_id = 0` (Primary Key): `pk_bytes -> binary_tuple | Tombstone`.
  - `index_id > 0` (Non-Unique Secondary): `sec_key_bytes || pk_bytes -> VersionPtr` (указывает на тот же `binary_tuple` в файле слоя без дублирования данных на диске).
  - `index_id | UNIQUE_TAG` (Unique Secondary Guard): `sec_key_bytes -> pk_bytes` (для $O(\log N)$ проверки уникальности в Adjudicator'е).
- Стратегия разбиения на шарды (`RangeShard`):
  - Почему по умолчанию все индексы одной таблицы (`table_id`) живут в одном диапазоне Adjudicator'а (1PC коммит для любых записей с вторичными индексами!).
  - Как крупные таблицы делятся на лексикографические диапазоны `[start_key, end_key)`.

### 5. Протокол транзакций и масштабирование Adjudicator'ов (1PC и межшардовый 2PC)
- **Инвариант разделения памяти Adjudicator'а и Storage**:
  - Проверка уникальности на $\le \tau_{\text{read}}$ выполняется по MVCC Storage, а Adjudicator хранит в RAM только изменения за последнее окно `max_txn_lifetime` (30–60 с) и автоматически вычищает более старые записи.
- **Одношардовый коммит (1PC Fast Path)**.
- **Межшардовый коммит (2PC Prepare / CommitDecision / Finalize)**:
  - Точный алгоритм `Prepare` с правилом **No-Wait на `PreparedLock`** (почему дедлоки невозможны математически).
  - Точка атомарности в Coordinator-партиции Journal (`CommitDecision`).
  - Восстановление после падения QP или одного из шардов Adjudicator'а.
- Поддержка диапазонных предикатных проверок (`SELECT ... FOR UPDATE` по диапазону) через интервальное дерево `RangeLockTree` внутри диапазонного шарда Adjudicator'а.

### 6. Устройство MVCC Storage Layer, `SafeTime` и ветвление (`Timeline`)
- Слои хранения в каждом шарде Storage (`InMemoryLayer` $\to$ иммутабельные `DeltaLayer` и `ImageLayer` на диске/S3 с чтением через `pread` и общим `PageCache`).
- Механизм **`SafeTime` (`applied_watermark_ts`)**: защита от «рваных чтений» (torn reads) между шардами Storage, когда один шард применил батч из Journal раньше другого.
- Алгоритм Copy-on-Write ветвления (`branch_create(src_tl, dst_tl, branch_ts)`) и обхода цепочки предков `cur_tl -> ancestor_tl` с занижением `bound_ts = min(bound_ts, ancestor_ts)`.
- Поддержка Change Feed (`subscribeTableChanges` с точным `commit_ts` watermark) для `ChangesWatcher` (мгновенная перезагрузка ACL `mysql.*` и `small_files` на всех узлах `mariadbd`).

### 7. Pushdown операций на Storage Layer и взаимодействие с `MemBuffer`
- Pushdown проекций (`ScanLayout`), границ индекса (`[lo, hi]` + `pageSizeHint`) и предикатов (`ScanFilter` / байткод выражений MariaDB без искажения типов `TIME`/`DATETIME`).
- Доказательство корректности слияния `UnionIter(MemBuffer, FilteredStorageStream)` для Read-Your-Own-Writes во всех случаях изменения строки.
- Pushdown агрегаций (`COUNT`, `SUM`, `MIN`, `MAX`, `GROUP BY`) при `!mem_buffer.anyInRanges(...)` и аналитический векторный контур (DuckDB поверх иммутабельных `ImageLayer`).

### 8. Поэтапный план реализации (Roadmap & Verifiable Milestones)
Чёткая последовательность из 5 фаз с критериями проверки (unit-тесты, двухузловой MTR `orthus_two_nodes`, Jepsen nemesis и бенчмарки `sysbench` / `TPC-C`).
