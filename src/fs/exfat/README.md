# `src/fs/exfat/` — exFAT с доступом только для чтения

`mod.rs` предоставляет `probe` и `mount`, которые принимают `BlockDevice` и
подключаются к VFS как read-only дерево. Чтение разделено на проверку boot
regions/геометрии, поиск system-файлов (FAT, allocation bitmap и compressed
upcase table), и адаптер `VfsNode`.

## Реализовано

- Проверяются подпись `EXFAT`, версия 1.00, загрузочные подписи и checksum
  основной и резервной boot regions; размеры/смещения проверяются на переполнение,
  ёмкость устройства и пересечение FAT/cluster heap.
- Монтирование выбирает активную FAT и allocation bitmap; проверяет границы и
  цепочки каталогов, файлов и system streams, циклы FAT и выделение кластеров.
- Каталоги разбирают file entry sets с checksum, Stream Extension и UTF-16
  именами. Upcase table используется для hash имён и регистронезависимого lookup.
- Чтение файла ограничивается `DataLength`; байты от `ValidDataLength` до
  `DataLength` выдаются нулями. `NoFatChain` обрабатывается как непрерывная
  последовательность кластеров; обычные потоки проходят FAT.
- Все узлы отдают стабильный номер записи, `FsStat`, read-only метаданные и
  отказывают на мутациях.

## Ограничения

- Поддерживаются только exFAT revision 1.00, стандартные 512–4096-байтные сектора,
  максимум две FAT и системные directory entry types. Неизвестный обязательный
  secondary entry отклоняется.
- Имена возвращаются через `String`; некорректные UTF-16 имена отклоняются.
- Нет записи, расширенных атрибутов, времён/прав exFAT, bitmap-кеширования между
  узлами, многопоточного кэша чтения и ремонта повреждённых томов.
- `probe` делает полную проверку обеих boot regions и геометрии, но system streams
  и файловые записи проверяются на `mount`/при обходе.

Host-интеграционные тесты: `host-tests/tests/exfat.rs`, запуск
`cargo test --manifest-path host-tests/Cargo.toml --test exfat`.
