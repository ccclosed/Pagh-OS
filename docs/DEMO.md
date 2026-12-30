# Демо-медиа и однокомандный бандл

`docs/demo.gif` / `docs/demo.mp4` — **настоящие снимки framebuffer** этого ядра под QEMU/OVMF: каждый кадр — это `screendump` гостевого framebuffer 1280×800, а ввод инжектится через QEMU monitor (`sendkey`) и QMP (`input-send-event`). Ничего не композитится и не постановочно готовится на хосте: обои, окна, терминал и курсор рисует само ядро и userspace-композитор.

MP4 — 18 с, 10 fps, от меню Limine до терминала в desktop-режиме. GIF — desktop-часть
тех же кадров, 16 с, 8 fps, 960×600 (меньше и без скачка палитры «Limine → desktop» на
первом кадре).

**Что именно записано.** **Desktop-вариант B** на ядре 2.24.0: автозапуск
`/mnt/etc/autorun` поднимает композитор (`/mnt/pd`, fbdev + evdev), тот открывает
`/mnt/pagh-terminal` — реальный пользовательский клиент, не демо-фолбэк. В окне
терминальной сессии набираются `uname -a`, `ls /mnt`, `cat /etc/os-release` и
`cat /etc/motd`; видно версию `2.24.0`, содержимое системного диска и набор
пользовательских бинарников (`pd`, `pagh-files`, `pagh-terminal`). Раньше здесь был
консольный вариант A 2.18.12 (shell, `paint`, `nano+`, `settings`) — он устарел вместе
с сюжетом, а способ съёмки остался тем же.

**Канал релиза.** Demo — третий, нестабильный канал: тег содержит `-demo` (сейчас
`2.24.0-demo`) либо образ собран из ветки `integration/demo`, и такая запись **обязана**
быть GitHub **Pre-release** (`prerelease: true`), никогда не Latest и не описываться как
production-ready; Latest остаётся за stable `vX.Y.Z` из `main` (правило #154, чек-лист —
`RELEASING.md`). Старый `2.18.12-demo` опубликован без флага — это ровно та ошибка, против
которой правило.

## Как это записывалось

1. Собрать release-ядро и статические клиенты:

   ```sh
   python3 tools/build.py stage --release
   rust-apps/pagh-desktop/build-static.sh
   tools/build-rust-app.sh rust-apps/pagh-files
   tools/build-rust-app.sh rust-apps/pagh-terminal
   ```

2. Сделать пустой 64-MiB диск, один раз загрузиться с ним, чтобы ядро само
   отформатировало ext2+WAL, и инжектить бинарники и рецепт через `debugfs`:

   ```sh
   qemu-img create -f raw /tmp/demo-disk.img 64M
   # boot once with -drive file=/tmp/demo-disk.img ... until "ext2 mounted at /mnt"
   debugfs -w -R "write <bin> /pd" /tmp/demo-disk.img
   debugfs -w -R "sif /pd mode 0100755" /tmp/demo-disk.img
   # same for pagh-files, pagh-terminal; then
   # /etc/autorun = rust-apps/pagh-desktop/desktop-autorun
   #                с заменой "--autostart files" на "--autostart terminal"
   ```

3. Загрузить headless с monitor- и QMP-сокетами; каждый кадр — `screendump -f png`,
   ввод — `sendkey <key> 20` (короткий hold, иначе клавиши на 10 fps теряются) и
   `input-send-event` с относительными осями для USB-мыши:

   ```sh
   qemu-system-x86_64 -machine pc -cpu max -m 1024M \
     -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE.fd \
     -drive if=pflash,format=raw,file=OVMF_VARS.fd \
     -drive file=fat:rw:iso_root,format=raw \
     -drive file=/tmp/demo-disk.img,format=raw,if=none,id=hd0 \
     -device virtio-blk-pci,drive=hd0 \
     -device qemu-xhci,id=xhci -device usb-mouse,bus=xhci.0 \
     -vga std -display none -serial file:serial.log \
     -monitor unix:/tmp/pagh_mon.sock,server,nowait \
     -qmp unix:/tmp/pagh_qmp.sock,server,nowait -no-reboot
   ```

   Загрузка снимается с частотой 1 fps до маркера `pagh-desktop:` в serial, затем
   10 fps; на 10 fps воспроизводится сжатая загрузка. **Горячих клавиш в записи нет:**
   `ctrl-alt-t` доходит и до kernel-shell, чей line discipline убивает foreground-джобу
   SIGINT'ом вместе с композитором; терминал поэтому стартует через `--autostart`.

4. Закодировать:

   ```sh
   # MP4: вся запись, 1280×800
   ffmpeg -framerate 10 -i o%05d.png -c:v libopenh264 -b:v 6M -s 1280x800 \
     -pix_fmt yuv420p -r 10 docs/demo.mp4

   # GIF: desktop-часть (кадры с 20-го), 960×600
   ffmpeg -start_number 20 -framerate 10 -i o%05d.png -frames:v 160 \
     -vf "fps=8,scale=960:-1:flags=lanczos,split[a][b];\
          [a]palettegen=max_colors=64:stats_mode=diff[p];\
          [b][p]paletteuse=dither=none" -loop 0 docs/demo.gif
   ```

   GIF нельзя кодировать одной палитрой вместе с загрузкой: палитра, выбранная по
   разнице кадров двух разных сцен, раздувает файл в сотни раз (24 МиB против 63 КиB),
   поэтому GIF начинается с desktop-части.

## Бандл `pagh-demo-x86_64.tar.gz`

Опубликованный архив распаковывается в каталог `pagh-demo-x86_64/` (поэтому в README
команда `tar xzf … && cd pagh-demo-x86_64`), в нём — `run.sh` и готовый `pagh-boot.img`
(образ с ESP и системным томом; самодостаточный, тулчейн Rust не нужен). Лаунчер бандла
ищет объединённый `OVMF.fd` или сплит-пару `OVMF_CODE.fd`/`OVMF_VARS.fd`, при первом запуске
копирует vars-шаблон рядом с собой и грузит QEMU (`-machine pc -cpu max -m 2048M`) с образом
как диском; `PAGH_HEADLESS=1 ./run.sh` грузится без окна и пишет `pagh-serial.log`,
`./run.sh --iso` грузит ISO-вариант вместо USB-образа. Desktop стартует сам: рецепт
`/mnt/etc/autorun` уже внутри тома (см. `--autorun` у `tools/mkimage.py`).

Собрать такой бандл из исходников (после `python3 tools/build.py stage --release`):

```sh
# ESP с ядром и конфигом Limine
dd if=/dev/zero of=pagh-boot.img bs=1M count=64
mkfs.vfat -F 32 -n PAGH pagh-boot.img
mcopy -i pagh-boot.img -s iso_root/* ::
# верхний каталог — ровно как в опубликованном архиве
mkdir -p pagh-demo-x86_64 && cp pagh-boot.img run.sh pagh-demo-x86_64/
tar czf pagh-demo-x86_64.tar.gz pagh-demo-x86_64/
```

Репозиторный `run.sh` — не тот же файл, что в бандле: в бандле лежит самостоятельный
лаунчер (только QEMU + OVMF, без сборки). Системный том с desktop собирается
`python3 tools/mkimage.py` (`--make-disk`/`--usb`/`--iso`) плюс `--autorun
rust-apps/pagh-desktop/desktop-autorun`: без рецепта образ загрузится в консольный shell
без desktop, и это ожидаемо.
