# MariaDB DSQL: Архитектурный дизайн дезагрегированной Multi-Writer СУБД с поддержкой Copy-on-Write ветвления

**Статус:** Архитектурная спецификация (редакция 2, с учётом ревью `questions.md`)  
**Базовые кодовые базы:** `/git/mdb-server/storage/orthus` (Query Processor layer), `/git/mariadb-branching` (ветка `pageserver`, Timeline & Layer Engine)

---

## 1. Контекст, цели и архитектурное позиционирование

### 1.1. Почему Neon недостаточен для Active-Active Stateless Compute, а GridGain 9 избыточен и конфликтует с семантикой MariaDB

В современных облачных СУБД сосуществуют два подхода к разделению вычислений и хранения (Disaggregated Storage & Compute):

1. **Подход Neon (Disaggregated Page Store — Single-Writer Compute)**:
   - На уровень хранения выносится только страничный ввод-вывод (`smgr` / `fil_space_t::io`) и накатка физического страничного WAL.
   - **Преимущество**: мгновенное $O(1)$ Copy-on-Write ветвление (`timeline_id`) и Point-in-Time Recovery (PITR).
   - **Фундаментальное ограничение**: на одной ветке (`timeline_id`) может работать **только один пишущий процесс СУБД**. Причина в том, что сам compute-узел владеет грязными страницами в `buf_pool`, выполняет физические B-tree page splits и держит таблицу блокировок `lock_sys` в локальной оперативной памяти. Два пишущих узла на одной ветке немедленно разрушат физическую структуру страниц B-дерева.

2. **Подход Amazon Aurora DSQL (Disaggregated Transaction & Storage Engine — Multi-Writer Stateless Compute)**:
   - Из процесса СУБД (**Query Processor, QP**) выносится не только хранение данных, но и **арбитраж транзакционных конфликтов (Adjudicator)**, **долговечный журнал коммитов (Journal)** и **обновление индексов (Storage)**.
   - Любое число процессов `mariadbd` одновременно принимают пишущие транзакции (`INSERT` / `UPDATE` / `DELETE`) в одни и те же таблицы без межпроцессных пессимистичных блокировок во время выполнения транзакции.
   - Незакоммиченные изменения накапливаются исключительно в локальной памяти сессии на QP (`MemBuffer`). Падение QP (`SIGKILL`) или `ROLLBACK` — это мгновенный no-op, не требующий ни Undo-логов в хранилище, ни фазы Crash Recovery при старте узла.

### 1.2. Почему `/git/mdb-server/storage/orthus` — готовый Query Processor для MariaDB DSQL

Плагин `ha_orthus` (`/git/mdb-server/storage/orthus`) уже реализует на стороне MariaDB **все клиентские механизмы Query Processor'а из Aurora DSQL**:
- **`MemBuffer` (`mem_buffer/mem_buffer.h`)** — потранзакционный write-back буфер в памяти соединения, хранящий первичные ключи, зеркальные записи вторичных индексов и tombstone'ы в едином отсортированном `std::map<KeyTuple, Staged>`.
- **`UnionIter` (`mem_buffer/union_iter.h`)** — итератор слияния локального `MemBuffer` со снапшотом бэкенда для обеспечения Read-Your-Own-Writes без отправки незакоммиченных данных в сеть.
- **`KeyTuple` (`core/key_tuple.h`) и `ignite::binary_tuple`** — каноническое `memcmp`-упорядоченное кодирование ключей и компактный бинарный формат строк (в рамках данного дизайна `KeyEncoder::appendFloat`, `appendDouble` и `appendDecimal` переводятся на **order-preserving кодировку**, чтобы `memcmp` строго совпадал с числовым порядком — см. §4.1).
- **Абстракция `OrthusClient` (`client/orthus_client.h`)** — узкая граница, отделяющая `ha_orthus` от конкретного сетевого хранилища.
- **Межузловая инфраструктура**: хранение полных MariaDB-схем в `EXTRA_META` с `VersionStamp`, общие таблицы прав `ORTHUS_MYSQL_*` с реактивным `ChangesWatcher`, двухслойный CAS-аллокатор `AUTO_INCREMENT` (`autoinc_segments.cpp`) и локальный кэш справочников `CACHED=YES` на базе 5-секундных lease (`CachedTables.md`).

Замена тяжеловесного кластера **GridGain 9 (GG9)** под интерфейсом `OrthusClient` на специализированный **DSQL-бэкенд (Adjudicator + Journal + Versioned MVCC Storage)** одновременно устраняет **5 архитектурных проблем GG9**, зафиксированных в документации `orthus`:

| Проблема в `Orthus + GridGain 9` | Как она решается в `MariaDB DSQL` |
|---|---|
| **1. Пессимистичные блокировки на чтении в RW-транзакциях**: в GG9 любой `get` или `scan(s >= k)` в RW-транзакциях берёт S/IX-блокировки до коммита (`Architecture.md` §3.4), а открытая RW-транзакция блокирует `CREATE INDEX` в статусе `REGISTERED` (`GG_UPSTREAM U26`). | **100% безблокировочные чтения**: `Transaction::begin()` фиксирует только метку времени $\tau_{\text{read}}$. Все чтения и сканы в RW- и RO-транзакциях читают иммутабельный MVCC-срез на $\tau_{\text{read}}$, не создавая состояния на сервере до вызова `commit()`. |
| **2. Дыра Write Skew на `UNIQUE` вторичных индексах** (`Architecture.md` §3.3): `check_unique_secondary_batch` делает `INDEX_BATCH_GET`, который не блокирует отсутствующий ключ в GG9; две параллельные транзакции вставляют дубликат. | **Двухэтапная проверка без блокировок**: отсутствие исторического дубликата на момент $\le \tau_{\text{read}}$ проверяется безблокировочным чтением из Storage, а одновременная вставка того же ключа в окне $(\tau_{\text{read}}, \tau_{\text{commit}}]$ атомарно отсекается в Adjudicator'е через `UniqueGuard`. |
| **3. HASH-партицирование и отсутствие порядка (`BackendOrder`)**: GG9 возвращает `StreamOrder::None` на full scan и `GroupsUnordered` на вторичных индексах, требуя `ShadowFilterIter`, `GroupWalk` и `ReopenGroupDrain`. | **Range-партицирование по `KeyTuple`**: ключи хранятся в лексикографическом порядке `(tenant_id, table_id, index_id, key_bytes)` с order-preserving кодировкой всех типов. Любой скан сразу имеет `StreamOrder::Total`; `ShadowFilterIter` и `GroupWalk` вырождаются. |
| **4. Неатомарность DDL, `EXTRA_META` и устаревших схем** (`Architecture.md` §3.10–3.11): падение узла между DDL в GG9 и записью в `EXTRA_META` оставляет повреждённый каталог, а сервер со старой схемой может вставить строку без нового индекса. | **Транзакционный каталог + проверка `VersionStamp`**: запись схемы в `EXTRA_META` и регистрация индексов коммитятся одним пакетом, а каждое чтение и `CommitRequest` передают `VersionStamp` затронутых таблиц и получают `SchemaChanged`, если схема устарела. |
| **5. Отсутствие ветвления (Branching) и PITR**: GG9 не поддерживает Copy-on-Write ветки или чтение на историческом состоянии. | **Дерево таймлайнов (`timeline_id`)**: каждое изменение версионируется по `(timeline_id, commit_ts)` внутри того же диапазонного шарда Storage, обеспечивая $O(1)$ создание/удаление/сброс (`reset`)/сравнение (`diff`)/продвижение (`promote`) веток и чтение `AS OF`. |

### 1.3. Требования к совместимости с готовыми приложениями MariaDB (целевой ориентир: Magento)
- **Поддерживаемые механизмы**:
  1. `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` / `RELEASE SAVEPOINT` — реализуется целиком в памяти сессии на QP через стек точек отката в `MemBuffer`.
  2. Распределённый `GET_LOCK` / `RELEASE_LOCK`, действующий между всеми серверами `mariadbd` кластера.
  3. Внешние ключи (`FOREIGN KEY`).
- **Документируемые отличия от InnoDB**:
  1. В первой версии используется только OCC (конфликт возвращается на `COMMIT`; пессимистичный режим может быть добавлен в следующих версиях). На `SKIP LOCKED` возвращается явная ошибка.
  2. Лимиты на длительность (`max_txn_lifetime = 60 с`) и объём буфера одной транзакции.
  3. Смешивание в одной пишущей транзакции таблиц `DSQL` и локального `InnoDB` запрещается до `COMMIT` (пока в плагине не реализован двухфазный `handlerton->prepare`), чтобы исключить частичный коммит при отказе Adjudicator'а.

---

## 2. Четырёхслойная архитектура системы

```text
+-----------------------------------------------------------------------------------+
| LAYER 1: Stateless Query Processors (N активных процессов mariadbd + ha_orthus)   |
|                                                                                   |
|  +-----------------------+  +-----------------------+  +-----------------------+  |
|  | Session / Transaction |  | MemBuffer + UnionIter |  | Pushdown Classifier   |  |
|  | tau_read + SchemaVer  |  | (RYOW + SAVEPOINT)    |  | ScanLayout/ScanFilter |  |
|  +-----------+-----------+  +-----------+-----------+  +-----------+-----------+  |
|              +--------------------------+--------------------------+              |
|                                         |                                         |
|                             DsqlOrthusClient (RPC)                                |
+--------------------+-----------------------------------------+--------------------+
                     |                                         |
     1. Чтения/Сканы | (0 блокировок, проверка SchemaVer,      | 2. Только на COMMIT:
        @ tau_read   |  прямой поход в Range Shard)            |    CommitRequest
                     |                                         v
                     |                        +-------------------------------------+
                     |                        | LAYER 2: Range-Sharded Adjudicators |
                     |                        |  - Начинают с 1 шарда на базу/ветку |
                     |                        |    и делятся под нагрузкой          |
                     |                        |  - Держат в RAM только ключи и      |
                     |                        |    диапазоны за max_txn_lifetime    |
                     |                        |  - Проверка OCC в (tau_read..now]   |
                     |                        +------------------+------------------+
                     |                                           |
                     |                               3. Атомарная запись батча
                     |                                  (1 партиция на шард + fencing)
                     |                                           v
                     |                        +-------------------------------------+
                     |                        | LAYER 3: Distributed Journal (WAL)  |
                     |                        |  - 1 партиция на шард Adjudicator   |
                     |                        |  - 1 писатель с fencing по epoch_id |
                     |                        |  - Кворум 2 из 3 AZ в облаке        |
                     |                        +------------------+------------------+
                     |                                           |
                     v                               4. Поток коммитов + safe_ts
+-----------------------------------------------------------------------------------+
| LAYER 4: Range-Partitioned MVCC Storage Layer (Pageserver / Tuple Store)          |
|                                                                                   |
|  - Шардирован по (tenant_id, table_id, index_id, key_bytes); ветки внутри шарда   |
|  - Дерево таймлайнов: timeline_id -> { ancestor_id, ancestor_ts, retain_ts[] }    |
|  - Водяной знак SafeTime (applied_watermark_ts[timeline_id]) на каждую ветку      |
|  - Слои: InMemoryLayer -> иммутабельные DeltaLayer / ImageLayer + общий PageCache |
|  - Собственный вычислитель выражений MariaDB над binary_tuple                     |
+-----------------------------------------------------------------------------------+
```

---

## 3. Служба времени и нумерации версий

### 3.1. Двухэтапная эволюция: от номера в Journal (1 шард) к `BoundedClock` (много шардов)

1. **Режим одношардового Adjudicator'а (Фазы 2–3)**:
   - Пока вся база/ветка обслуживается одним шардом Adjudicator'а и одной партицией Journal (начальная конфигурация любой новой базы — см. §4.2), не требуется ни `Commit-Wait`, ни `TimeLeader`:
   - `commit_ts` — это строго монотонный номер записи в партиции Journal (рядом с которым для запросов `AS OF TIMESTAMP` сохраняется физическое время коммита).
   - Перед первым чтением транзакция запрашивает у Adjudicator'а последний зафиксированный номер (`read_ts`), Adjudicator подтверждает своё лидерство по эпохе, а Storage отвечает на чтение, как только применил запись с номером $\ge \text{read\_ts}$.
2. **Режим многошардового кластера (Фаза 4 — несколько шардов Adjudicator'а и 2PC)**:
   - При разделении базы на несколько шардов Adjudicator'а вместо центрального TSO включается локальный модуль **`BoundedClock`**, возвращающий за ~30 нс интервал истинного времени:
     $$\text{BoundedClock::now()} \;\longrightarrow\; [\;t_{\text{earliest}},\; t_{\text{latest}}\;], \qquad \text{где } t_{\text{latest}} - t_{\text{earliest}} = 2\varepsilon$$

### 3.2. Два режима синхронизации `BoundedClock` (единый режим на весь кластер)

**Инвариант однородности**: источник времени (`PTP/ClockBound` либо `LAN-Heartbeat`) выбирается один раз при запуске для всего кластера. Смешивать разные источники времени внутри одного кластера запрещено. Если на узле ошибка часов превышает допустимый порог ($\varepsilon > \varepsilon_{\max}$) или источник синхронизации потерян, узел немедленно выводится из обслуживания транзакций.

```rust
pub struct TimeInterval {
    pub earliest_us: u64, // нижняя граница истинного времени (в микросекундах от эпохи)
    pub latest_us: u64,   // верхняя граница истинного времени
}

pub trait BoundedClock: Send + Sync {
    fn now(&self) -> TimeInterval;
    fn wait_until_earliest_past(&self, target_ts_us: u64);
}
```

1. **Режим А: Облачный / Аппаратный PTP (`ClockBound` / PHC)**
   - **AWS EC2**: `/dev/ptp_ena` (`/dev/ptp0`) либо link-local NTP `169.254.169.123`; демон `ClockBound` публикует `[earliest, latest]` через `/var/run/clockbound/shm0` ($\varepsilon \approx 20\text{–}100\text{ мкс}$).
   - **Azure VM**: `/dev/ptp_hyperv` ($\varepsilon \approx 50\text{–}200\text{ мкс}$).
   - **GCP VM / KVM**: `/dev/ptp_kvm` и `169.254.169.254` ($\varepsilon \approx 200\text{–}500\text{ мкс}$).
   - Если демон `ClockBound` не запущен, верхняя граница ошибки берётся из системного вызова `ntp_adjtime()` через поле **`timex.maxerror`** (которое ядро Linux гарантированно увеличивает на $500\text{ ppm}$ между синхронизациями, в отличие от `esterror`), поэтому для низкого `Commit-Wait` требуется частый опрос локального PHC (`poll 0` в `chronyd`).

2. **Режим Б: Программный LAN-Heartbeat (для on-premise и тестовых стендов без PTP)**
   - Один из узлов выбирается опорным генератором (`TimeLeader`).
   - **Защита от скачка времени назад при перезапуске/смене `TimeLeader`**: при вступлении в должность новый `TimeLeader` читает максимальный timestamp, записанный во всех партициях Journal ($\tau_{\max\_\text{journal}}$), и инициализирует базовое смещение своих монотонных часов `CLOCK_MONOTONIC_RAW` не ниже:
     $$T_{\text{base}} = \max(\text{wall\_clock\_us},\; \tau_{\max\_\text{journal}} + 2\varepsilon_{\max} + 1)$$
   - Остальные узлы каждые $\Delta_{\text{hb}} = 5\text{ мс}$ обмениваются 4 метками $(t_1, T_2, T_3, t_4)$ с `TimeLeader` и по окну из $W = 16$ замеров с учётом дрейфа кварца $\rho = 100\text{ ppm}$ вычисляют:
     $$k^* = \arg\min_{k \in [1..W]} \left( \frac{\text{rtt}_k}{2} + \rho \cdot (t - t_k) \right), \qquad \varepsilon(t) = \frac{\text{rtt}_{k^*}}{2} + \rho \cdot (t - t_{k^*})$$

### 3.3. Протокол `Future Stamping` + `Commit-Wait`
1. **На старте транзакции (`BEGIN`)**: $\tau_{\text{read}} = \text{clock.now().latest\_us}$.
2. **На коммите транзакции (`COMMIT`) в Adjudicator'е**:
   - Каждый участвующий шард Adjudicator'а $A_i$ вычисляет строго монотонный:
     $$\text{proposed\_ts}_i = \max(\text{max\_seen\_ts}_i + 1,\; \text{clock}_i.\text{now().latest\_us} + \Delta_{\text{apply}, i})$$
     и немедленно обновляет $\text{max\_seen\_ts}_i \leftarrow \text{proposed\_ts}_i$.
   - Итоговая метка коммита: $\tau_{\text{commit}} = \max_i(\text{proposed\_ts}_i)$.
   - После подтверждённой записи в Journal координатор вызывает `clock.wait_until_earliest_past(commit_ts)` и возвращает `COMMIT OK`.

---

## 4. Пространство ключей и Range-Партицирование

### 4.1. Структура `StorageKey` и Order-Preserving кодирование

**Инвариант размещения веток на шардах Storage**: чтобы родительская ветка и все её дочерние ветки всегда находились на **одном и том же** шарде Storage (разделяя общий `PageCache` и позволяя локально выполнять `Union` / `COUNT(*)` без пересылки строк предка по сети), шардирование Storage выполняется по префиксу `(tenant_id, table_id, index_id, key_bytes)`, а `timeline_id` хранится внутри шарда!

```rust
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShardRoutingKey {
    pub tenant_id: u32,
    pub table_id: u64,
    pub index_id: u32,        // 0 = Primary Key, 1..N = Secondary Indexes
    pub key_kind: KeyKind,    // DataRow = 0, UniqueGuard = 1
    pub key_bytes: Box<[u8]>, // order-preserving memcmp-кодировка из KeyEncoder
}
```

**Исправление кодировки типов в `orthus::KeyEncoder`**:
В текущей реализации `/git/mdb-server/storage/orthus/core/key_tuple.h` методы `appendFloat`, `appendDouble` и `appendDecimal` не сохраняют числовой порядок при `memcmp`. В `MariaDB DSQL` они переводятся на строгую order-preserving кодировку:
- **`FLOAT` / `DOUBLE`**: IEEE-754 big-endian, где для положительных чисел ($\ge +0.0$) инвертируется старший знаковый бит (`^ 0x80...`), а для отрицательных чисел инвертируются все 32/64 бита (`^ 0xFF...`).
- **`DECIMAL`**: каноническое бинарное кодирование фиксированной точности и масштаба колонки (`precision, scale` из `ColumnDesc`) по алгоритму `my_decimal2binary` из MariaDB (инверсия знакового бита и поразрядная упаковка по 9 десятичных цифр в 4 байта big-endian).

**Кодирование записей таблицы и индексов**:
1. **Primary Key (`index_id = 0, key_kind = DataRow`)**:
   - `key_bytes = encoded_pk_bytes`
   - `value = binary_tuple` всей строки (или `Tombstone` при удалении).
2. **Неуникальный вторичный индекс (`index_id > 0, key_kind = DataRow`)**:
   - `key_bytes = encoded_sec_key_bytes || encoded_pk_bytes`
   - `value = encoded_pk_bytes` (**без** физических файловых указателей `VersionPtr`, чтобы компакция слоёв PK никогда не делала записи вторичного индекса висячими и допускала независимое размещение индекса).
3. **Сторож уникальности для `UNIQUE` вторичного индекса (`index_id > 0, key_kind = UniqueGuard`)**:
   - Если в уникальном ключе **нет `NULL`-колонок** (`!keyHasNullPart(key)`):
     * `key_bytes = encoded_sec_key_bytes` (без `pk_bytes`), `value = encoded_pk_bytes` владельца.
   - Если хотя бы одна колонка уникального ключа равна **`NULL`** (`keyHasNullPart(key) == true`):
     * по семантике SQL / MariaDB две строки с `NULL` не конфликтуют между собой, поэтому к `key_bytes` добавляется суффикс `encoded_pk_bytes` (`encoded_sec_key_bytes || encoded_pk_bytes`).

### 4.2. Стратегия шардирования Adjudicator'а и Journal
1. **Начальное размещение (1 шард на базу)**:
   - Любая новая база данных (независимо от того, 10 в ней таблиц или 100) начинает работу в **одном шарде Adjudicator'а**.
   - Благодаря этому обычные транзакции, меняющие сразу несколько таблиц (`orders`, `order_items`, `stock`), целиком попадают в один шард Adjudicator'а и коммитятся за **1 шаг (1PC)** без двухфазного протокола.
   - Деление шарда Adjudicator'а по границам `ShardRoutingKey` происходит автоматически только тогда, когда нагрузка или потребление памяти превышает порог одного узла.
2. **Партиции Journal и Fencing**:
   - Каждому шарду Adjudicator'а соответствует **ровно одна своя партиция Journal** (и все записи в одной партиции принадлежат одной ветке `timeline_id`).
   - У каждой партиции Journal в каждый момент времени есть ровно один активный писатель (данный шард Adjudicator'а) с монотонно растущим номером эпохи **`epoch_id`**.
   - При перевыборах нового Adjudicator'а партиция Journal запечатывает старую эпоху (**fencing**, аналогично BookKeeper ledger fencing) и отвергает любые запоздавшие записи от «зомби»-Adjudicator'а со старым `epoch_id`.
   - В облачном развёртывании запись в Journal считается подтверждённой после сохранения в кворуме минимум из **2 зон доступности (из 3 AZ)**; в однозонном ДЦ — после сохранения на основном и резервном узле журнала.

---

## 5. Протокол Adjudicator'а: 1PC, диапазонные предикаты и межшардовый 2PC

### 5.1. Двухуровневая проверка и структуры памяти Adjudicator'а
Проверка любой транзакции (длительностью не более `max_txn_lifetime = 60 с`) делится на две части:
1. **Историческая проверка на момент $\le \tau_{\text{read}}$ (выполняется Query Processor'ом через чтение из Storage)**:
   - Для `INSERT` и `UPDATE` уникальных ключей (PK и `UNIQUE` вторичных индексов) QP обязательно выполняет безблокировочное чтение из Storage на $\le \tau_{\text{read}}$, убеждаясь, что ключ не занят исторической записью, созданной более 60 секунд назад.
2. **Проверка конкурентных коммитов в окне $(\tau_{\text{read}}, \tau_{\text{commit}}]$ (выполняется Adjudicator'ом в RAM)**:

```rust
pub struct AdjudicatorShard {
    pub shard_id: u32,
    pub epoch_id: u64,
    pub max_seen_ts: u64,
    /// Множество всех незавершённых коммитов и Prepare (для расчёта safe_watermark_ts):
    pub in_flight_ts: BTreeSet<u64>,
    /// История последних коммитов по точечным ключам за окно max_txn_lifetime (60 с):
    pub recent_commits: BTreeMap<ShardRoutingKey, u64>,
    /// Очередь для фоновой очистки старых записей за O(1):
    pub expiry_queue: VecDeque<(u64, ShardRoutingKey)>,
    /// Краткоживущие замки фазы Prepare для 2PC: ключ -> (tx_id, prepared_ts, expire_ts)
    pub prepared_locks: BTreeMap<ShardRoutingKey, (u128, u64, u64)>,
    /// Защитные диапазоны активных Prepared-транзакций (для SELECT ... FOR UPDATE):
    pub prepared_ranges: Vec<(ShardRoutingKey, ShardRoutingKey, u128, u64)>,
}
```

### 5.2. Одношардовый коммит (1PC Fast Path — 1 RTT)
1. QP отправляет в шард $A_i$ запрос:
   `Commit1PC { tx_id, timeline_id, schema_versions, read_ts, read_keys, read_ranges, mutations }`.
2. $A_i$ атомарно проверяет:
   - совпадение `schema_versions` затронутых таблиц с текущими `VersionStamp` в каталоге (при расхождении возвращает `Err(SchemaChanged)`);
   - `now_earliest - req.read_ts <= max_txn_lifetime`;
   - **Точечные конфликты**: для каждого $k \in \text{read\_keys} \cup \text{mutations.keys}()$:
     * $k \notin \text{prepared\_locks}$;
     * $\text{recent\_commits.get}(k).\text{unwrap\_or}(0) \le \text{req.read\_ts}$.
   - **Диапазонные конфликты (`SELECT ... FOR UPDATE` против фантомов)**:
     * для каждого прочитанного диапазона $[lo, hi] \in \text{read\_ranges}$ проверяется по `recent_commits.range(lo..=hi)` и `prepared_locks.range(lo..=hi)`, что ни один ключ внутри $[lo, hi]$ не был изменён с $\tau > \text{req.read\_ts}$ и не находится в `Prepare`;
     * для каждого изменяемого ключа $m \in \text{mutations.keys}()$ проверяется, что он не попадает ни в один активный `prepared_ranges`.
3. При успехе $A_i$ вычисляет:
   $$\tau_{\text{commit}} = \max(\text{max\_seen\_ts} + 1,\; \text{clock.now().latest\_us} + \Delta_{\text{apply}})$$
   обновляет $\text{max\_seen\_ts} \leftarrow \tau_{\text{commit}}$, регистрирует $\tau_{\text{commit}}$ в `in_flight_ts`, обновляет `recent_commits[k] = commit_ts`, записывает батч в свою партицию Journal (вместе с `safe_watermark_ts = min(in_flight_ts) - 1`), удаляет $\tau_{\text{commit}}$ из `in_flight_ts`, ждёт `clock.wait_until_earliest_past(commit_ts)` и возвращает `Ok(commit_ts)`.

### 5.3. Межшардовый коммит (2PC поверх Adjudicators с защитой от гонки Abort/Commit)
Когда транзакция затрагивает несколько шардов $A_1, \dots, A_m$ (где $A_1$ — первый участвующий шард, чья партиция Journal является **координирующей партицией** для данной транзакции):

1. **Фаза 1: Параллельный `Prepare` с правилом No-Wait**:
   - Координатор параллельно отправляет `Prepare(tx_id, read_ts, schema_versions, keys_i, ranges_i)` во все участвующие шарды $A_i$.
   - На каждом $A_i$ выполняются те же проверки точечных и диапазонных конфликтов, что и в §5.2 (включая правило **No-Wait**: при столкновении с чужим `prepared_locks` или `prepared_ranges` немедленно возвращается `Err(Conflict)`).
   - Если конфликтов нет, $A_i$ вычисляет $\text{proposed\_ts}_i = \max(\text{max\_seen\_ts}_i + 1, \text{clock}_i.\text{now().latest\_us} + \Delta_{\text{apply}})$, добавляет $\text{proposed\_ts}_i$ в `in_flight_ts`, вешает `prepared_locks[k] = (tx_id, proposed_ts_i, now + lease_ms)` и возвращает `Ok(proposed_ts_i)`.
2. **Точка атомарности в партиции Journal первого шарда $A_1$ (CAS по `tx_id`)**:
   - Вычисляется $\tau_{\text{commit}} = \max_i(\text{proposed\_ts}_i)$.
   - Координатор записывает `CommitDecision { tx_id, commit_ts, shards[] }` в партицию Journal шарда $A_1$.
   - **Защита от гонки с таймаутом (`CommitDecision` vs `AbortDecision`)**:
     * Исход транзакции `tx_id` однозначно определяется **первой** записью по `tx_id` в партиции Journal шарда $A_1$.
     * Если у какого-либо шарда $A_i$ истёк `lease_ms` на `prepared_locks`, он **не имеет права** просто снять блокировки в памяти: сначала в партицию Journal шарда $A_1$ записывается `AbortDecision(tx_id)` (который проходит только в том случае, если `CommitDecision(tx_id)` ещё не был записан!), и только после подтверждения записи `AbortDecision` шарды снимают `prepared_locks` и удаляют `proposed_ts_i` из `in_flight_ts`.
     * Если же первым в Journal попал `CommitDecision(tx_id)`, любой последующий `AbortDecision(tx_id)` отклоняется, а если первым попал `AbortDecision(tx_id)`, запоздавший `CommitDecision(tx_id)` от зависшего координатора отклоняется и клиент получает ошибку.
3. **Фаза 2: `Finalize` + `Commit-Wait`**:
   - На всех $A_i$ замки `prepared_locks[k]` переводятся в `recent_commits[k] = commit_ts`, а `proposed_ts_i` удаляется из `in_flight_ts`.
   - После `clock.wait_until_earliest_past(commit_ts)` клиенту возвращается `COMMIT OK`.

---

## 6. Устройство MVCC Storage Layer, `SafeTime` и операции над ветками (`Timeline`)

### 6.1. Поветочный водяной знак `SafeTime` (`applied_watermark_ts[timeline_id]`)
1. **Изоляция водяных знаков по веткам**:
   - Каждый шард Storage ведёт отдельный водяной знак `applied_watermark_ts[timeline_id]` для каждой активной ветки, чтобы остановка или задержка тестовой ветки никогда не задерживала чтения в основной ветке `main`.
2. **Строгий расчёт `safe_watermark_ts` без обгона незавершённых коммитов**:
   - С каждым закоммиченным батчем и каждым периодическим heartbeat'ом (раз в 1–2 мс) шард Adjudicator'а передаёт через свой поток Journal значение:
     $$\text{safe\_ts} = \begin{cases} \min(\text{in\_flight\_ts}) - 1, & \text{если } \text{in\_flight\_ts} \ne \varnothing \\ \max(\text{max\_seen\_ts},\; \text{clock.now().earliest\_us}), & \text{если } \text{in\_flight\_ts} = \varnothing \end{cases}$$
   - Благодаря этому `applied_watermark_ts[timeline_id]` в Storage **никогда не может обогнать** транзакцию, находящуюся в фазе `Prepare` или ожидающую записи в Journal.
3. **Поведение чтения при `read_ts > applied_watermark_ts`**:
   - Чтение в ветке `tl` проверяет только `applied_watermark_ts[tl]` на затронутых этим запросом шардах Storage (а для данных, наследуемых от родительской ветки `parent_tl`, достаточно `applied_watermark_ts[parent_tl] >= ancestor_ts`, что выполняется сразу после создания ветки).
   - На активно пишущем шарде `Future Stamping` двигает `applied_watermark_ts` впереди текущего времени; если же запрос пришёл на простаивавший шард, первое чтение ждёт очередного heartbeat'а (до 1–2 мс, с жёстким верхним таймаутом `read_sync_timeout_ms`).

### 6.2. Слои хранения (`InMemoryLayer` $\to$ `DeltaLayer` $\to$ `ImageLayer`) и правила сохранения Tombstone
1. **`InMemoryLayer` и `DeltaLayer`**:
   - Свежие версии ключей буферизуются в `InMemoryLayer` и сбрасываются на диск/S3 в иммутабельные `DeltaLayer` файлы.
2. **Правило сохранения Tombstone в дочерних ветках**:
   - Если в дочерней ветке `dst_tl` строка была удалена (записан `Tombstone`), компактор `DeltaLayer` **не имеет права удалять этот `Tombstone`**, пока у ветки `dst_tl` есть предок (`ancestor_id != None`) и данный диапазон ключей не материализован в полном срезовом **`ImageLayer`** самой ветки `dst_tl`.
   - Как только для диапазона построен полный `ImageLayer` ветки `dst_tl` на метке $T_{\text{img}}$, чтение на $\tau \ge T_{\text{img}}$ останавливается на этом `ImageLayer` и больше не спускается к предку, после чего старые `Tombstone` безопасно удаляются.

### 6.3. Жизненный цикл и операции над ветками (`Timeline`)
1. **Создание ветки (`branch create`) — атомарная защита от GC и `Commit-Wait`**:
   - Под глобальной блокировкой GC проверяется, что целевая метка `branch_ts >= gc_cutoff_ts` у исходного таймлайна (а если `branch_ts < src_tl.ancestor_ts` — рекурсивно проверяется цепочка предков, которым физически принадлежат данные на момент `branch_ts`); если версии уже удалены сборщиком мусора, возвращается явная ошибка `Err(PointInTimeTooOld)`.
   - Если ветка создаётся на текущий момент (`branch_ts = clock.now().latest_us`), в предке атомарно регистрируется `retain_ts = branch_ts`, после чего сервер вызывает **`clock.wait_until_earliest_past(branch_ts)`** перед ответом клиенту, чтобы ни один коммит, начатый после ответа «ветка создана», не попал в `branch_ts`.
2. **Чтение и скан с обходом предков (`get` и `openIndexScan`)**:
   - На каждом шаге перехода от текущего таймлайна `cur_tl` к его предку `cur_tl.ancestor_id` верхняя граница видимости версий **и для точечного чтения (`get`), и для диапазонного скана (`openIndexScan`)** понижается по единой формуле:
     $$\text{bound\_ts}_{\text{next}} = \min(\text{bound\_ts}_{\text{cur}},\; \text{cur\_tl.ancestor\_ts})$$
3. **Дополнительные операции над ветками (для ИИ-агентов и CI/CD)**:
   - **`branch delete`**: удаляет таймлайн ветки и снимает её точку удержания `retain_ts` с предка, разблокируя фоновую сборку мусора.
   - **`branch reset`**: мгновенно сбрасывает ветку к состоянию родителя (или к новой точке `branch_ts`), отбрасывая дельта-слои ветки.
   - **`branch diff`**: сканирует только собственные слои ветки (`InMemoryLayer` + `DeltaLayer`) и возвращает список вставленных, изменённых и удалённых ключей относительно `ancestor_ts` без чтения всего объёма родительской базы.
   - **`branch promote` (сделать ветку основной)**: временно приостанавливает запись в родительскую ветку, проверяет отсутствие в родителе коммитов с $\tau > \text{branch\_ts}$ (при наличии возвращает отказ, чтобы не потерять коммиты) и атомарно переключает указатель основной ветки на дочернюю.

---

## 7. Pushdown операций на Storage Layer и взаимодействие с `MemBuffer`

### 7.1. Архитектура вычисления выражений в Storage Layer
В существующем коде `/git/mdb-server/storage/orthus/core/pushdown/program.h` выполняет только **классификацию** дерева `Item*` (решая, какие части `WHERE` безопасно спускать в хранилище), тогда как само вычисление выполнял внешний движок. В `MariaDB DSQL` внутри шарда Storage реализуется собственный **векторный/кортежный вычислитель выражений (`StorageExprEval`)** непосредственно над полями `ignite::binary_tuple` со строгим соблюдением правил MariaDB для `NULL`, `DECIMAL`, `pack_time` и таблиц коллаций:

| Класс операции | Интерфейс в `orthus` | Как исполняется на шарде Storage |
|---|---|---|
| **1. Проекция колонок** | `ScanLayout` (`core/scan_layout.h`) | При чтении `binary_tuple` со слоя Storage вырезает только запрошенные в `columnSlots` поля (+ колонки PK). |
| **2. Границы и лимит скана** | `IndexBound lo/hi`, `ScanDirection`, `pageSizeHint` | Прямой `BTree` seek к `lo` (или `hi` для `Backward`) и остановка после `pageSizeHint` живых строк (`LIMIT` / `MIN` / `MAX` за 1 RTT). |
| **3. Фильтрация строк (`WHERE`)** | `ScanFilter` + `StorageExprEval` | Вычисление сериализованного дерева/байткода предиката из `ScanFilter` модулем `StorageExprEval` над `binary_tuple` на стороне Storage до отправки в сеть. |
| **4. Агрегация (`COUNT`, `SUM`, `MIN`, `MAX`, `GROUP BY`)** | Новый метод `OrthusClient::aggregate(...)` + `select_handler` | При `!mem_buffer.anyInRanges(...)` каждый шард Storage сливает свои слои с предками внутри того же шарда на срезе `(timeline_id, read_ts)` и возвращает готовые агрегаты групп. |

### 7.2. Строгая корректность `ScanFilter` при непустом `MemBuffer` (Read-Your-Own-Writes)
Поскольку в `ScanLayout` всегда включены колонки PK (`PK-always-projected`), при `mem_buffer.anyInRanges == false` фильтрация и агрегация выполняются целиком на стороне Storage. Если же `mem_buffer.anyInRanges == true`, скан идёт через `UnionIter(dirty = MemBuffer, snapshot = StorageCursor)`, а при скане по вторичному индексу записи из `dirty_pk_set` не отфильтровываются до `UnionIter`, что гарантирует корректное погашение старых значений индекса.

---

## 8. Поэтапный план реализации (Roadmap & Verifiable Milestones)

```text
Фаза 1 [Order-preserving KeyEncoder (FLOAT/DOUBLE/DECIMAL) + SAVEPOINT в MemBuffer]
  -> verify: [Unit-тесты KeyTuple memcmp-порядка для отрицательных чисел/разных scale и откатов SAVEPOINT]
Фаза 2 [Одношардовый DSQL Storage + Adjudicator + Journal (с fencing по epoch_id) на базе ветки pageserver]
  -> verify: [Cargo-тесты OCC (PK, UNIQUE с NULL, FOR UPDATE read_ranges), SafeTime и операций над ветками]
Фаза 3 [Реализация DsqlOrthusClient : public OrthusClient в /git/mdb-server/storage/orthus]
  -> verify: [Прохождение ctest, MTR (включая orthus_two_nodes) и сценариев совместимости Magento]
Фаза 4 [Модуль BoundedClock + Range-шардирование Adjudicator/Storage + межшардовый 2PC (CAS Commit/Abort)]
  -> verify: [Тесты отсутствия Torn Reads, гонки CommitDecision/AbortDecision и Jepsen nemesis]
Фаза 5 [Вычислитель StorageExprEval для ScanFilter и агрегаций в Storage + бенчмарки sysbench / TPC-C]
  -> verify: [Сравнение пропускной способности и p95 latency на 2..4 активных пишущих узлах mariadbd]
```
