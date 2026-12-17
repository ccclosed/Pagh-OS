# pagh-http

HTTP/1.1 и TLS 1.3 поверх userspace `TcpStream`. `ppkg` использует
`get(host, port, path, secure)`; клиент не вызывает kernel-fetch API.
Общий с reference-тестами код HTTP, DER/X.509, SAN, цепочки доверия и подписей
подключается из `src/net` через `#[path]`.

Каждое TLS-соединение получает свой верификатор и флаг успешной аутентификации.
Запрос отправляется только после проверки chain, SAN, времени и
CertificateVerify. CA-бандл тот же, что у reference-реализации; fallback на
cleartext и альтернативные источники энтропии отсутствует. RNG использует
`getrandom(2)` и прерывает процесс при потере энтропии.

Тело ограничено 32 MiB, заголовок — 32 KiB. Обязателен единственный корректный
Content-Length; chunked, неоднозначное framing и Content-Encoding кроме identity
отвергаются. Не поддерживаются redirects, proxy и HTTP/2. Connect timeout — 10 с
на адрес, таймаут чтения/записи — 15 с. DNS выполняет resolver стандартной libc.

Тесты и явные production/test-ppkg прогоны входят в `tools/host_tests.py`.
Для живой проверки TLS:

```sh
cargo run --example fetch --target <host> \
  --config 'unstable.build-std=["std","panic_abort"]' -- \
  deb.debian.org /debian/dists/stable/InRelease
```
