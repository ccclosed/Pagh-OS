# ppkg

Статический Linux/musl ELF: HTTP/TLS, верификация подписанного Debian-репозитория,
индекс, резолвер и streaming-установка выполняются в ring 3.
Общие чистые алгоритмы предоставляет `crates/pagh-pkg-core`, сеть — `crates/pagh-http`.

```sh
python3 tools/build-ppkg.py
python3 tools/build.py stage --release
```

Обычный boot доставляет `/ppkg` отдельным Limine-модулем. Shell запускает
`/mnt/usr/bin/ppkg`; команды `update`, `show`, `list`, `install`, `setmirror`
могут выполняться в разных процессах. Состояние находится в `/mnt/var/lib/ppkg`.
`--root PATH` выбирает другой корень, `--suite SUITE` — suite репозитория.
`install --progress=ansi|cr|plain` управляет shared-моделью прогресса;
`--quiet` подавляет вывод установки.

`fs.rs` обходит компоненты через dirfd с `O_NOFOLLOW`; `install_fs.rs`
исполняет проверенный metadata-план двумя проходами. Корень закреплён на всё
время команды, конечные файлы пересоздаются без следования по ссылкам,
hardlink проверяется по inode после создания. Точная пара `lib64 -> usr/lib64`
разрешена общим планировщиком. Запись файла считается законченной после проверки
размера, режима и sync; при ошибке текущий незавершённый файл удаляется.

`tools/host_tests.py` проверяет алгоритмы, реальную ФС хоста, отдельные процессы
и отказ production от тестового ключа. `tools/e2e.py ppkg-userspace` проверяет
настоящий ELF в Pagh с обычным ядром и отдельным test-repo бинарником.
Ограничения, формат состояния и цепочка доверия:
[`docs/ppkg-userspace.md`](../../docs/ppkg-userspace.md).
