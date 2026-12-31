# `src/fs/` — ext2 + WAL-журнал и USB read-only ФС

Совместимая с ext2 (Linux-маунтабельная) файловая система на реальном диске с собственным
write-ahead-log журналом для crash-consistency. Чистая логика над трейтом `BlockDevice`
(`drivers::mod`) — ядро-тесты гоняют её через RAM-мок.

## Файлы

| Файл | Роль |
|---|---|
| `mod.rs` | Корень; enum `FsError`, подключения FAT32/ISO9660/exFAT |
| `mount.rs` | Чистая USB mount policy: проверка `/usbN`/`/usbNpM`, типов и `MS_RDONLY` |
| `identify.rs` | USB-only распознавание read-only ФС; не участвует в boot `/mnt` и format policy |
| `fat32/mod.rs` | FAT32 read-only VFS: проверенная геометрия BPB, каталоги, LFN и цепочки кластеров |
| `iso9660/mod.rs` | ISO9660/Joliet read-only VFS с ограниченным Rock Ridge/SUSP |
| `exfat/mod.rs` | exFAT read-only VFS с проверкой allocation bitmap и upcase table |
| `format_policy.rs` | Политика «можно ли форматировать это устройство»: чистый `core`-модуль **без I/O** — `Probe` (инкрементальный классификатор boot-области: ext2-magic / MBR+GPT / blank / foreign) и `format_allowed(layout, has_valid_superblock, allow_destructive)`; host-тесты гоняют его напрямую (P50). Магия ext-семейства лежит по `SUPERBLOCK_OFFSET + SB_MAGIC_OFFSET` (1024 + 0x38), а не по 1024 |
| `journal.rs` | WAL-журнал: `Journal`, `Txn`, `JournalArea` — кольцевой лог, атомарные мультиблочные транзакции, CRC-коммиты, crash-consistent `recover()` |
| `device.rs` | I/O-половина решения «можно ли форматировать»: `probe_boot_area(dev)` читает первые 1 MiB чанками по 4 KiB с ранним выходом и кормит `format_policy::Probe`; общий код boot-пути и shell-меню `disk` |
| `readonly.rs` | Общие методы `VfsNode` для FAT32, ISO9660 и exFAT: `is_read_only` и отказ `ReadOnly` при изменении файлов, каталогов и прав |
| `ext2/mod.rs` | Состояние `Ext2Fs`, доступ к блокам, метаданные inode, преобразование ошибок `fs_to_vfs` |
| `ext2/volume.rs` | Геометрия, форматирование, распознавание, монтирование и восстановление WAL |
| `ext2/transaction.rs` | `Tx`: рабочий набор блоков, аллокаторы, косвенная адресация, запись данных перед коммитом метаданных |
| `ext2/directory.rs` | Обход и изменение каталогов, симлинки и хардлинки. `rename_new` меняет имя файла или каталога на свободное в пределах одного родителя за одну WAL-транзакцию, сохраняя inode, `..` и счётчики ссылок. Формат одной записи остаётся в `dir.rs` |
| `ext2/file.rs` | Чтение, запись и усечение файлов |
| `ext2/nodes.rs` | Адаптеры `Ext2Dir`, `Ext2File`, `Ext2Symlink`, `Ext2Opaque` и их общие методы `inode_metadata!` |
| `ext2/shared.rs` | Кэш `MAP_SHARED` обычных файлов (до 4096 страниц). Ключ включает inode, его поколение и номер страницы. У кэша и PTE отдельные ссылки на кадр; при повторном использовании номера inode новый файл получает свои страницы. `read` и `write` учитывают кэш, `flush_pages` записывает до 64 соседних страниц за транзакцию. |
| `ext2/structs.rs` | On-disk `#[repr(C)]`-структуры с compile-time фиксацией размеров (`Ext2SuperBlock` 0x88 B, `Ext2GroupDesc` 32 B, `Ext2Inode` 128 B, `JournalSuper` 56 B и др.), магии (`S_IFREG/S_IFDIR/S_IFLNK`), unaligned read/write, CRC32 |
| `ext2/alloc.rs` | Битмап-примитивы: `alloc_bit`, `set/clear/test_bit`, `count_set_bits`; `alloc_block`/`free_block`/`alloc_inode`/`free_inode` с синком счётчиков sb/GD |
| `ext2/dir.rs` | Движок каталогов: `iter_entries` (строгая валидация тайлинга `rec_len`), `find`, `init_dot_entries`, `insert_into_block` (расщепление slack донора), `remove_from_block` (слияние `rec_len` с предыдущей), `DirEntry`, `min_rec_len` |
| `ext2/inode.rs` | Чтение block map: `block_for_offset` — 12 direct + single/double/triple indirect (`PTRS_PER_BLOCK=1024`); дыры → `None` |
| `ext2/runs.rs` | `block_path` вычисляет индекс в `i_block` и до трёх косвенных индексов без выделения памяти в куче. Один расчёт используют чтение, выделение и освобождение блоков. `lookup` ограничивает серию смежных блоков границей листа, дырой, разрывом или лимитом запроса. Host-тесты `ext2_runs` проверяют границы, обратное преобразование пути в номер блока и ошибки I/O. |
| `ext2/symlink.rs` | Чистый (`core`-only, host-тестируемый) расчёт формы симлинка и учёта ссылок: `plan` (fast ⟺ цель+NUL ≤ 60 байт, иначе slow), `is_fast`, `target_shape` (Fast/Slow/Corrupt — границы `i_size` до аллокации), `owns_data_block` (удаление решает по `i_blocks`, не по `i_size`), `fast_target`, `inline_words`/`inline_bytes`, `unlink_action`, `link_bump`; host-свойства — `host-tests/src/properties/ext2_links.rs` |
| `ext2/bounds.rs` | Чистые (`core`-only, host-тестируемые) границы полей из образа: `dir_blocks(i_size, fs_blocks)` — `i_size` каталога обязан быть кратен `BS` и ≤ размера ФС, иначе `Corrupt` **до** цикла по блокам (см. SECURITY.md); host-свойства — `ext2_bounds.rs` |

## Ключевые символы

- `FsError::{BadSuperBlock, BadJournal, OutOfSpace, NotFound, AlreadyExists, IoError, NameTooLong, Corrupt, FileTooBig}`.
- `Ext2Fs`: `format(dev)`, `mount(dev) -> Arc<dyn VfsNode>`, `mount_fs(dev) -> Arc<Ext2Fs>`,
  `has_valid_superblock(dev)`, `read_file/write_file/truncate_file/create/unlink`, `sync()` (no-op),
  `read_fs_block/read_inode/lookup_entry/read_dir_entries`,
  `create_symlink(parent, name, target) -> ino`, `read_symlink(ino) -> Vec<u8>`,
  `link(parent, name, target_ino)`.
- `Journal`: `format`, `open`, `begin() -> Txn`, `log_block`, `commit`, `recover() -> u32`, `next_seq()`.

## Константы

| Константа | Значение |
|---|---|
| `BS` | 4096 (размер блока), `SECTORS_PER_BLOCK=8` |
| `EXT2_MAGIC` | `0xEF53`, `EXT2_ROOT_INO=2`, `EXT2_FIRST_INO=11` |
| `FMT_LOG_BLOCKS` / `JOURNAL_RESERVE_BLOCKS` | 64 / 65 (журнал сразу после ext2-региона) |
| `MAX_GROUP_BLOCKS/INODES` | 32768 (группа 128 MiB, u16-счётчики) |
| `BYTES_PER_INODE` | 16 KiB (floor `MIN_INODES=32`) |
| `TX_DATA_BLOCKS` | 64 (чанк большой записи на транзакцию) |
| `JDESC_MAX_TARGETS` | 254 |
| Магии журнала | `JNL_MAGIC = "PAGHJNL\1"` — **свой формат, не jbd2** |

## Как работает

### On-disk
- Суперблок на байте 1024, 4 KiB-блоки, `rev_level=1`, все feature-флаги сняты — Linux
  маунтит как обычный ext2. GD-таблица на блоке 1 + реплика в начале каждой группы.
- Журнал живёт после ext2-региона: журнал-суперблок + 64 кольцевых блока лога.
  Таргеты транзакций обязаны быть `< fs_blocks`.

### Block groups
- Формат многогрупповой: всё устройство минус 65 блоков журнала, группы по 32768 блоков
  (регион дополнительно ограничен `u32::MAX` блоков, слишком маленькая хвостовая группа
  отбрасывается).
- `Tx::alloc_zeroed_block`/`alloc_new_inode` сканируют ВСЕ группы (раньше только группу 0 —
  каждая ФС упиралась в 128 MiB).
- `reconcile_free_counts` на монтировании пересчитывает свободные счётчики по битмапам
  и чинит sb/GD, если разъехались.

### Чтение / запись
- **Read**: чанками по `BS`; `block_for_offset` резолвит блок (дыры читаются нулями); кламп в `i_size`.
- **Write**: отказ при записи за `u32::MAX` (`FileTooBig`). Большие записи режутся на транзакции
  по 64 data-блока. `map_or_alloc` выделяет direct/indirect блоки; при полной перезаписи блока
  disk-read пропускается (RMW резал throughput вдвое).
- **Ordered-mode journaling**: file data пишется на финальные места ДО метадата-транзакции
  (коммиченные метаданные никогда не указывают на несуществующие данные); по WAL едут
  только метаданные (битмапы, inode, indirect, sb, GD).
- Мутирующие операции сериализованы `spin::Mutex` `tx_lock` от снимка `sb`/`gds` до
  публикации результата; `journal` удерживается отдельно на WAL-запись и flush. Оба
  захватываются только из process context, не маскируют IF и сохраняют порядок
  `tx_lock → journal → inner` (снимок `inner` отпускается до WAL, `journal` — до публикации).
  `inner` остаётся коротким spinlock для чтения/публикации метаданных. При `lx_selftest`
  `EXT2_IF_CHECK` снимает фактические IF/ticks, пока длинный lock ещё удерживается; потеря
  IF выводит `LXSELFTEST apt_e2e FAIL`, который валит local-mirror `ppkg update/install` E2E.
- **Truncate**: рост — zero-fill через write-путь чанками 64 KiB; усадка — одна journal-транзакция.
- **Времена inode**: `utimensat`/`futimesat` пишут `atime`/`mtime`/`ctime` одной
  WAL-транзакцией (знаковые 32-битные Unix-секунды ext2). Новые inode получают
  времена создания и новую `i_generation`; старый fd не может поменять времена
  inode, уже переиспользованного после `unlink`.
- **Create/unlink**: `create` — inode + dir-блок с `.`/`..` для каталогов; `unlink` требует
  пустой каталог. Сканы lookup'ов read-only — `map_or_alloc` на дырах не зовётся
  (аллокация «просто для поиска» текла на ранних ошибках).

### Симлинки и хардлинки (контракт `docs/EXT2-LINKS.md`)
- **Форма симлинка** выбирается чистой `ext2/symlink.rs::plan`: цель ≤ 59 байт (то есть цель
  вместе с терминирующим NUL укладывается в 60 байт `i_block`) — **fast**, `i_blocks = 0`,
  блока данных нет; цель ≥ 60 байт — **slow**, один блок данных (`i_blocks = BS/512`), цель с
  offset 0, хвост блока нули (NUL после цели получается сам). Граница проверена на e2fsprogs
  1.47.3: 59 — fast, 60 — slow; ошибка на единицу теряет последний символ цели на Linux-маунте.
- **Чтение**: `read_symlink(ino)` отдаёт ровно `i_size` байт цели. Fast ⟺ `i_blocks == 0 &&
  i_size ≤ 60` (у нас xattr выключен, `i_file_acl == 0`, поэтому linux-тест
  `i_blocks - ea_blocks == 0` сводится к `i_blocks == 0`). Нет первого блока у slow-ссылки или
  inode не симлинк → `Corrupt` (обрезанная цель молча увела бы вызывающего на другой путь).
  **Границы:** `i_size` — недоверенный ввод; slow-цель ≤ одного
  блока (`BS`), fast — ≤ 60 inline-байт, всё иное (`i_size > BS`, или `i_blocks == 0 &&
  i_size > 60`) → `Corrupt` **до** аллокации: `vec![0u8; i_size]` из 4-гигабайтного поля
  убивал ядро, а текст цели нельзя читать как карту блоков. Форма классифицируется один раз
  (`symlink::target_shape`), удаление решает только по `i_blocks` (`symlink::owns_data_block`).
- **Каталоги:** число блоков каталога — из `bounds::dir_blocks`
  (кратность `BS`, ≤ `s_blocks_count`) во всех путях (`read_dir_entries`, `lookup_entry`,
  `insert_dirent`, `unlink`); иначе crafted `i_size` заставлял один lookup сканировать
  ~1M блоков.
- **Цель хранится дословно** — это сырые байты (не обязательно UTF-8), никакой нормализации.
- **Хардлинк**: `link(parent, name, target_ino)` — тот же inode, `i_links_count += 1`, один
  dirent, ни одного нового блока (проверяется host-свойством и in-guest тестом). Цель-каталог
  отвергается (`AlreadyExists`): у каталога `i_links_count` считает `.`/`..`, а не имена.
- VFS-адаптеры каталогов, файлов и симлинков сообщают идентичность своего
  `Ext2Fs`; `Ext2Dir::link` отвергает узел другого экземпляра до использования
  номера inode. `fsync` открытых файлов и каталогов вызывает `Ext2Fs::sync`;
  текущая ordered-WAL реализация коммитит записи в самих мутирующих операциях.
- **Удаление по учёту ссылок**: для не-каталога `unlink` смотрит `i_links_count` — при `> 1`
  только уменьшает счётчик (блоки и inode не трогаются: их читают оставшиеся имена), при `== 1`
  освобождает блоки+inode и обнуляет счётчик. Каталог освобождается **целиком всегда** (его
  счётчик — про `.`/`..`, хардлинков на каталоги не бывает), иначе `rmdir` тёк бы inode и блок.
  Всё — в одной транзакции с удалением dirent.
- **Транзакции**: `create_symlink` — один `Tx`; slow-блок берётся через `Tx::data_block`, то есть
  пишется на финальное место до коммита метаданных (ordered mode): коммитнутая ссылка не может
  указывать на незаписанный блок. `link` — один `Tx` (inode цели + dirent). Операция трогает
  ≤ 7 метаблоков при лимите WAL в 61.
- **Тип узла**: `node_for` диспетчеризует явно — `Ext2Dir` / `Ext2Symlink` / `Ext2File` /
  `Ext2Opaque` (чужой inode: device/fifo). Симлинк **никогда** не отдаётся как `Ext2File`:
  `read` на fast-ссылке истолковал бы текст цели как номера блоков и вернул бы произвольный
  блок диска. `write_file`/`truncate_file` отказывают любому не-`S_IFREG` inode.
- `link_target` и guest-видимые `readlink`/`lstat` идут через `VfsNode::readlink()`
  (`docs/procfs.md` §6.1); ext2 переопределяет его через `Ext2Fs::read_symlink`.

### Журнал на RAM-диске: атомарность без дюрабильности

Когда `/mnt` смонтирован с RAM-диска (`drivers::memdisk`, образ едет на загрузочном
носителе), журнал **не даёт дюрабильности**: перезагрузка стирает модуль целиком, а
`flush` на RAM-диске — no-op, поэтому восстанавливаться после сбоя питания не из
чего. Он даёт **атомарность внутри сессии**: мутация, оборванная ошибкой на середине,
не оставляет живое дерево полуприменённым, потому что метаданные едут одной
транзакцией. Для настоящей дюрабильности нужен реальный носитель (NVMe, позже
SATA/USB), либо live-системе — initramfs (tar → ramfs), а не образ ФС в памяти.

### Журнал
- On-disk транзакция = `[Descriptor][Data]*N[Commit]`; Descriptor держит до 254 таргетов,
  Commit — magic + seq + CRC32 по всем data-блокам. Коммит-запись — точка **атомарности**: по ней
  `recover()` отличает закоммиченную транзакцию от оборванной. **Дюрабильность**: `commit` шлёт
  `BlockDevice::flush()` (NVMe FLUSH / VIRTIO_BLK_T_FLUSH) дважды — после коммит-записи (журнал
  доехал до носителя → транзакция реплеится после краха) и после checkpoint'а, до сдвига `head`
  (иначе сдвиг мог бы объявить лог пустым, пока данные ещё в кэше устройства).
  `recover()` флашит реплейнутые образы перед записью опустошённого лога. На RAM-моке и на
  устройствах без кэша `flush` — no-op по умолчанию в трейте.
  **Best-effort:** если устройство не объявляет `VIRTIO_BLK_F_FLUSH`, крейт завершает запрос как
  no-op (`vendor/virtio-drivers/src/device/blk.rs:143`), и барьер на нём ничего не гарантирует —
  ядро этого не проверяет и не логирует. NVMe FLUSH (opcode 0x00) шлётся безусловно, там
  барьер честный. P24 проверяет, что барьеры действительно дают crash-consistency при волатильном кэше.
- `commit`: проверка лимитов, reclaim всего лога при нехватке места (чекпойнтинг синхронный),
  валидация таргетов. Reclaim персистит новый `tail` **до** записи транзакции: завёрнутая запись
  ложится ровно на слот, который называл старый `tail`, и без этого крах после коммит-записи
  оставлял бы on-disk `tail`, не указывающий на дескриптор, — `recover` остановился бы на нём и
  потерял закоммиченную транзакцию.
- `Journal::format` пишет пустой суперблок **и обнуляет первый блок лога**: кольцо переживает
  свою ФС, а `recover` всегда стартует с `tail == 0`, поэтому без этой инвалидации первая запись
  прошлой инкарнации (её `seq == 1` совпадает с новым `next_seq`) прошла бы проверку цепочки и её
  старые образы легли бы в свежую ФС.
- `recover()` (на mount, до построения корня): скан от `tail`, реплей только валидных
  descriptor+commit с совпадением seq и CRC32; реплей идемпотентен. **Живость записи определяет
  `seq` против персистентного `next_seq`, а не `head == tail`**: сдвиг `head`
  персистится *после* checkpoint'а, поэтому `head == tail` после краха означает «суперблок не
  двигался», а не «лог пуст». Записи с `seq < next_seq` подтверждены суперблоком (уже
  зачекпойнчены) и **пропускаются** — иначе старый образ лёг бы поверх нового; реплей идёт по
  цепочке от `next_seq`, первая битая/незакоммиченная запись останавливает скан.
- Тот же таргет, залогированный дважды: побеждает поздняя запись.

### Монтирование и владение томом (из `boot.rs::init_fs`)
Владелец тома определяется WAL-суперблоком: `Ext2Fs::is_pagh_volume` читает
`JournalArea` и сверяет `JNL_MAGIC = "PAGHJNL\1"` и `log_blocks != 0`. Маркер пишет
только `Ext2Fs::format`, поэтому структурно валидный ext2 без него — **чужой** и
автоматически не трогается. Загрузка монтирует только свой том: либо выбранный
человеком в boot-меню (`src/boot_menu.rs`), либо (без выбора) первый найденный;
чужой ext2/ext4 показывается в меню как `FOREIGN fs` и остаётся нетронутым.
`mount` → валидация (magic, block size, счётчики, `s_inode_size`) → feature-слова
(`FILETYPE`; read-only `SPARSE_SUPER`|`LARGE_FILE`; всё остальное — extents, 64BIT,
FLEX_BG, `HAS_JOURNAL` — `FsError::Unsupported`) → `Journal::open` + `recover()` →
`reconcile_free_counts` → `Arc<Ext2Fs>`.

### USB read-only mount path

USB discovery дополнительно распознаёт FAT32, ISO9660 и exFAT и публикует для них
append-only `fs_class` в `/dev/uevent` v2 с флагом `READ_ONLY`. Этот путь не расширяет
boot-классификатор разделов: `/mnt`, boot marker, WAL, форматирование и `provision::seed`
остаются на прежней политике Pagh ext2. `mount(2)` допускает только зарегистрированные
имена `usbN`/`usbNpM` и их точную точку `/usbN`/`/usbNpM`; `ext2` требует `flags == 0` и
проверку WAL-маркера до mount, а `vfat`/`fat32`, `iso9660` и `exfat` требуют ровно
`MS_RDONLY`. Остальные типы и сочетания флагов отклоняются. Read-only-узел передаёт свой
режим VFS mount table; `umount2` не вызывает `flush` для таких томов. Для hot-unplug mount
reservation занимает имя до завершения I/O, не удерживая spinlock на время чтения.

На текущем этапе нет записи и форматирования этих трёх ФС, а mount основан только на
явном выборе типа и совпадающем probe. Ограничения парсинга и поддерживаемые варианты
форматов перечислены в документации соответствующих модулей.

**Форматирование раздела возможно только из boot-меню**: `F`, затем имя устройства
набирается целиком. `format_policy` больше не даёт автоматическому пути форматировать
раздел — она осталась политикой для shell-команды `disk setup` и для RAM-диска с
носителя (единственное устройство, которое автоматический путь может отформатировать
сам: он исчезает при выключении, и терять в нём нечего). Правила `format_allowed` те же:
валидный суперблок → `Refusal::ExistingFilesystem`; MBR/GPT → `Refusal::PartitionTable`;
прочие ненулевые данные → `Refusal::ForeignData`; `PAGH-FORMAT`-маркер в секторе 0
(`format_policy::OPT_IN_MARKER`) — разрешение. Зонд идёт по 4 KiB с ранним выходом и
запускается **лишь после неудачного mount**, так что happy path ничего не платит.

## Зависимости

- **От:** `drivers::BlockDevice` (`read_block`/`write_block` по 512-байтным секторам;
  реализуют `virtio::blk`, `nvme` и тестовый мок), `sync::spinlock`, `vfs` (VfsNode/VfsError/FsStat).
  Направление vfs←fs инвертировано намеренно: fs зависит от vfs, а boot подшивает корень fs в vfs-дерево.
- **На неё:** `boot.rs` (`init_fs`: mount/format), shell-команда `fscrash` (демо mount +
  journal recover), `test/fs_prop_tests.rs`, `test/mock_block.rs`.

## Грабли

- Детектор ext-суперблока обязан сравнивать магию по `SUPERBLOCK_OFFSET + SB_MAGIC_OFFSET`
  (1024 + 0x38), а не по 1024: иначе **любой** ext2/ext4 классифицируется как `Foreign`,
  а `Refusal::Ext2Like` не срабатывает никогда. `SB_MAGIC_OFFSET` экспортируется и
  детектором, и host-тестом P50.

- `inode_location` отвергает мусорные inode-номера через `Corrupt`, а не клампит — кламп
  алиасил чужой слот inode-таблицы и освобождал произвольные блоки.
- `free_block` игнорирует блоки ниже `s_first_data_block` — иначе заворачивался и освобождал
  мусорный бит.
- `iter_entries` требует точного тайлинга `rec_len` по `[0, BS)` — любое отклонение → `Corrupt`.
- VfsNode-адаптеры держат `cached_size` как фоллбэк для `size()`, если `read_inode` упал
  (report 0 заставлял инсталляторы копировать пустой ld-linux.so).
- Симлинк нельзя отдавать как `Ext2File`: у fast-ссылки `i_block` — это **текст цели**, и
  `read_file`/`block_for_offset` прочитали бы его как номера блоков (чтение произвольного блока).
  Поэтому `node_for` диспетчеризует по `i_mode`, а `write_file`/`truncate_file` отвергают всё,
  кроме `S_IFREG`.
- `i_links_count` никто не восстанавливает: `recover()` реплеит только закоммиченные транзакции,
  `reconcile_free_counts` чинит лишь счётчики свободного по битмапам, fsck нет. Ошибка учёта
  ссылок необратима — правила зафиксированы в `ext2/symlink.rs` и покрыты host-свойствами.
- Удаление последней ссылки при **открытом** fd по-прежнему не защищено (узел живёт в `Arc`,
  блоки могут быть переиспользованы) — известное ограничение.
- Имя вставляется в каталог с повторной проверкой **внутри** транзакции (`insert_dirent`):
  внешний `lookup_entry` в `create/link` работает вне tx-лока, и двойная вставка одного имени
  создала бы два dirent на один inode, сломав учёт ссылок.
- Имя с `/` отвергается писателем (`check_new_entry`): путь всегда разбивается до вызова, а
  запись с разделителем в имени больше никогда не найдётся (`lookup_entry` режет по `/`) —
  недостижимый и неудаляемый файл.
