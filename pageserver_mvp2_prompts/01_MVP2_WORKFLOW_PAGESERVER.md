# MVP-2 Workflow 1: Дисковые слои, Delta-сжатие страниц, `.frm`-каталог и Компакция в `mdb_pageserver`

## Цель
Модернизируй `mdb_pageserver` (`/git/mariadb-branching/src/protocol.rs`, `/git/mariadb-branching/src/pageserver.rs`) и C++ заголовок `/git/mdb-13/storage/innobase/include/pageserver_protocol.h`:
1. Переведи хранение тел страниц из RAM (`Vec<u8>`) на дисковый файл слоёв с `pread` (`std::os::unix::fs::FileExt::read_exact_at`), оставив в памяти только 24-байтные дескрипторы `PageEntry { offset: u64, len: u32, is_delta: bool }`.
2. Реализуй **Delta-сжатие страниц** при записи новой версии поверх существующей в том же таймлайне и реконструкцию полной 16 КБ страницы при чтении.
3. Добавь версионированное по LSN хранилище `.frm` файлов (`PS_OP_PUT_FRM = 8`, `PS_OP_LIST_FRMS = 9`).
4. Добавь операцию компакции слоёв (`PS_OP_COMPACT = 10`), сворачивающую цепочки дельт в базовые 16 КБ образы (`ImageRecord`).

## Спецификация

### 1. Формат Delta-записи страницы (`encode_delta` / `apply_delta`)
- Когда `put_page(timeline_id, space_id, page_no, eff_lsn, new_page)` сохраняет страницу размера 16384 байта:
  - Если для `(space_id, page_no)` в этом `timeline_id` уже есть предыдущая версия `base_page` (и глубина цепочки дельт `< 8`), вычисляется список изменившихся диапазонов `[u16 offset, u16 len, bytes]`.
  - Если суммарный размер `delta_bytes.len() < new_page.len() / 2`, в `pageserver.wal` записывается `is_delta = true` и компактный `delta_bytes`, иначе записывается полный образ `new_page` (`is_delta = false`).
- В памяти `Timeline::pages` хранит `BTreeMap<(u32, u32), BTreeMap<u64, PageSlice>>`, где:
  ```rust
  #[derive(Debug, Clone, Copy)]
  struct PageSlice {
      wal_offset: u64,
      len: u32,
      is_delta: bool,
  }
  ```
- При `get_page(timeline_id, space_id, page_no, req_lsn)`:
  - Собирает цепочку `PageSlice` от найденной версии назад до ближайшего базового образа (`is_delta == false`), читая байты с диска через `wal_reader.read_exact_at(&mut buf, slice.wal_offset)` (потокобезопасный `pread` без захвата мьютекса записи!), и последовательно накатывает дельты на базовый образ.

### 2. Версионирование `.frm` файлов (`PS_OP_PUT_FRM`, `PS_OP_LIST_FRMS`)
- В `Timeline` добавь:
  `frm_meta: BTreeMap<String /* normalized rel_path */, BTreeMap<u64 /* lsn */, FrmRecord>>`
- `PS_OP_PUT_FRM`:
  - Записывает в `pageserver.wal` запись `WAL_REC_FRM` и обновляет `tl.frm_meta[rel_path][eff_lsn]`.
- `PS_OP_LIST_FRMS(timeline_id, req_lsn)`:
  - Обходит цепочку `timeline_id -> ancestor_timeline_id` с занижением `upper_lsn = upper_lsn.min(ancestor_lsn)`.
  - Для каждого известного `rel_path` находит последнюю версию на `<= upper_lsn`.
  - Возвращает все записи с `deleted == false` (`PsFrmMetaHeader + frm_bytes`).

### 3. Компакция (`PS_OP_COMPACT`)
- Проходит по всем `(space_id, page_no)` в `timeline_id`: если последняя версия страницы хранится как `is_delta == true`, материализует полные 16 КБ и записывает их как базовый образ (`is_delta == false`), а также удаляет промежуточные версии между старыми LSN, которые не нужны ни одной точке из `retain_lsns`.

## Верификация
```bash
cd /git/mariadb-branching && RUSTFLAGS='-D warnings' cargo test --locked --bin mdb_pageserver
```
Тесты в `src/pageserver.rs` должны проверять:
1. Что мелкие изменения 16 КБ страницы сохраняются как компактные дельты (`len < 512` байт вместо 16384), а `get_page` восстанавливает страницу байт-в-байт.
2. Что `put_frm` и `list_frms` корректно версионируют создание, изменение (`ALTER`) и удаление (`DROP`) `.frm` файлов между родительской и дочерними ветками на разных LSN.
3. Что `compact` сворачивает цепочки дельт, сохраняя доступность версий на точках `retain_lsns` дочерних веток.
