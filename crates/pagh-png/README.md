# pagh-png

Общий код иконок Files и композитора. `decode_png` возвращает `DecodedPng`
с байтами RGBA8 или `None` для неподдерживаемого изображения. Поддерживаются
нечересстрочные PNG с 8 битами на канал и типами цвета 0, 2, 4, 6.

`deflate` читает stored/fixed/dynamic-блоки и сжимает данные с помощью
fixed Huffman и LZ77. Вывод холста в PNG и PPM остаётся в `pagh-desktop`.
Библиотека не зависит от оконного протокола или типов холста.

Тесты кодека входят в `python3 tools/host_tests.py`. Проверки пикселей,
скриншотов и иконок запускаются командой `cargo test --locked` в каталогах
`rust-apps/pagh-desktop` и `rust-apps/pagh-files`.
