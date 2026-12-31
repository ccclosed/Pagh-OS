# `src/net/` — собственный TCP/IP-стек

В обычном ядре остаются сетевые пакеты и TCP/UDP-сокеты. HTTP/TLS, DNS-клиент
reference-конвейера, X.509, CA-бандл и криптографические верификаторы компилируются
в ядро только с `kernel_pkg_reference`. Обычный `ppkg` использует musl resolver и
userspace-сокеты; `crates/pagh-http` подключает чистые HTTP/X.509/TLS-алгоритмы и
тот же CA-бандл через `#[path]`. Описание kernel-fetch ниже относится к reference.

Полностью своя реализация (без сетевых крейтов): IPv4/IPv6, ARP/NDP, ICMP/ICMPv6, DHCP,
TCP с window scaling/SACK/Reno, UDP, DNS, HTTP(S). Канал — `e1000` или USB-RNDIS
(`link.rs`), стек не знает, какой драйвер его обслуживает. Всё изменяемое — в одном
`Stack` под одним спинлоком (`static NET: Spinlock<Option<Stack>>`).

Дисциплина локинга: **каждая точка входа исполняется в thread-контексте** (выделенный
net-поток или bounded locked-step помпы); из IRQ-контекста стек не трогается — вложенность
локов не может дедлокнуться. NIC (e1000) поллится, IRQ-обработчика нет.

## Файлы

| Файл | Роль |
|---|---|
| `mod.rs` | Корень: `Stack`, лок `NET`, init, poll-цикл, `net_thread`, публичный TCP/UDP API, DNS `resolve`, `ping`, `nc_echo`, demo echo-сервисы |
| `link.rs` | Канальный уровень: `Link::{E1000, UsbRndis}`, активный канал, `send`/`recv`, позднее подключение RNDIS, `counters()`/`running()` |
| `netstats.rs` | Чистые (`core`-only) атомарные счётчики канала: байты/пакеты RX и TX, снимок `LinkCounters`. Host-свойство `net_counters` |
| `wire.rs` | Чистые wire-форматы + encode/decode: Ethernet, ARP, IPv4/IPv6 (+ext headers), ICMP/ICMPv6/NDP/RA, UDP, TCP (MSS/WS/SACK-опции), internet checksum. Юнит-тесты инлайн |
| `arp.rs` | Link-слой: `ArpTable` (IPv4, RFC 826), `NdpTable` (IPv6, RFC 4861); парковка кадров + rate-limited запросы |
| `ip.rs` | IPv4/IPv6: next-hop роутинг, TX-фрагментация v4, RX-реассемблинг обоих семейств, ICMP echo-ответы, SLAAC (`ra_apply`), разрешение ping-waiter'ов |
| `udp.rs` | Таблица UDP-сокетов + DHCP-клиент (`DhcpClient`, RFC 2131) |
| `tcp.rs` | Полный автомат TCP: `TcpSock`/`TcpTable`, sliding window со scaling, SACK, Reno, RTO-оценка, zero-window probing |
| `dns.rs` | Чистый билдер DNS-запросов + парсер A/AAAA (hardened, panic-free) |
| `http.rs` | Чистый билдер HTTP/1.1 GET + парсер головы ответа (`HeadParse`) |
| `http_fetch.rs` | Эффектный HTTP GET поверх стека для пакетного фетчера (`http_get`, `fetch_deb`) |
| `tls.rs` | HTTPS через `embedded-tls` (TLS 1.3) поверх стека: `TlsTransport`, мини-`block_on`, `KernelRng`, `KernelProvider`/`KernelVerifier` — handshake-адаптер к `tls_auth`. **Fail-closed**: без валидной цепочки до CA-бандла, SAN-авторизации хоста, пройденного clock gate и корректного `CertificateVerify` handshake обрывается (у `embedded-tls` ветка «нет верификатора ⇒ пропустить проверку» недостижима — `verifier()` всегда `Ok`). Диагностика больших потоков (#19): байт-трейс `TLS_RAW_IN`/`TLS_READ_POLLS`/`TLS_READ_PENDING`, watchdog `stage=stall` со снапшотом flow-control сокета (`tcp::TcpSock::diag`) и строка `stage=done ... bytes_per_s=` на каждый завершённый fetch |
| `x509.rs` | Чистый строгий DER-ридер + минимальный X.509-парсер для верификатора: `parse_certificate` (TBS целиком как вход подписи, SPKI, SAN, basicConstraints, validity в **i64**), байты `signatureValue` + enforce «внешний AlgorithmIdentifier == TBS» (RFC 5280 §4.1.1.2) |
| `hostname.rs` | RFC 6125 hostname/SAN-матчинг: wildcard только целым левым лейблом SAN (ровно один лейбл хоста), host-side `*` — всегда отказ, IP-литералы — по октетам |
| `tls_verify.rs` | Диспетчер подписей сертификатов: RSASSA-PKCS1-v1_5 (SHA-256/384/512, мин. модуль 2048 бит), ECDSA P-256/P-384, Ed25519; RSA-PSS явно отклоняется. Крейты `rsa`/`p384`/`ed25519-dalek` (pure-Rust, vendored) |
| `tls_chain.rs` | Trust anchors (raw DER Name + ключ) + построитель цепочки: leaf → intermediates → anchor по **байт-равенству** issuer/subject; подпись каждого звена через `tls_verify`; `cA=TRUE` обязателен у всех эмитентов (отсутствие basicConstraints — отказ); validity всех сертификатов; **clock gate**: `now < 2025-01-01` → `ChainError::Clock` (незаданный RTC = «не знаю который час» = отказ). Неудавшийся одноимённый intermediate не затеняет якоря (откат к anchor set всегда); при полном отказе возвращается **первая** ошибка name-match по порядку сообщения. `ChainError::{NoAnchor, IncompleteChain, Expired, NotYetValid, Clock, NotCa, Verify}` |
| `ca_bundle.rs` | **Сгенерированный** (tools/gen_ca_bundle.py) trust-anchor бандл: метка + raw DER самоподписанных корней (ISRG Root X1/X2 — цепочки Let's Encrypt, которыми подписан deb.debian.org; GTS R1/R4 — CDN). Это **вся** доверенная выдача: HTTPS-зеркало под другим корнем отвергается (перегенерация бандла — осознанный акт, пины sha256 в `SELECTION`). Разбирается парсером ядра один раз за загрузку и кэшируется в `net::tls::ANCHORS`; обновлять только перегенерацией, файл коммитится; P48 доказывает валидность каждого якоря kernel-парсером и диспетчером подписей |
| `tls_auth.rs` | Однократное server-authentication-решение, подключённое к handshake: `authenticate_server(entries, host, anchors, now)` = chain verify (через `tls_chain`) + hostname-авторизация **только по SAN** (dNSName для DNS-цели, iPAddress по октетам для IP-литерала; CN-fallback отсутствует, отсутствие/битость SAN — отказ) + экспорт leaf-ключа (`LeafKey`, owned) для шага CertificateVerify. Плюс точное сообщение RFC 8446 §4.4.3 (`certificate_verify_message`) и `verify_certificate_verify(scheme, cipher_suite_hash_len, hash, sig, key)`: транскрипт-хеш гейтится шириной хеша **negotiated cipher suite** (32 для `Aes128GcmSha256`), а не длиной хеша схемы — схема задаёт только дайджест подписи, поэтому P-384/RSA-PSS-384/512 листья проверяемы (три бэкенда не мёртвые). Хост не задан → `NoHostname`; ключ вне supported surface → `UnsupportedLeafKey` |
| `progress.rs` | Однострочный `\r`-прогресс загрузок |

## Ключевые символы

- `init() -> Result<(), NetError>` — PCI enumerate, затем канал: e1000, иначе USB-RNDIS;
  если есть xHCI, но телефон ещё не перечислен, строится `Stack` без канала, и `step`
  подхватывает RNDIS, как только он появится. Без e1000 и xHCI — `Err(NoDevice)`,
  boot продолжается.
- `poll()`, `net_thread()` (спавнится из `boot.rs`), `Stack::step()`, `Stack::input_frame()`.
- **«Установилось» = рукопожатие состоялось, а не `state == Established`.** Пир,
  который отвечает и закрывается одним залпом (HTTP/1.0 `Connection: close`,
  одноразовый сервер), прогоняет сокет `SYN-SENT → ESTABLISHED → CLOSE-WAIT`
  внутри ОДНОГО прохода poll: равенство `state == Established` этот момент не
  ловит никогда, и `connect(2)` уходил в таймаут, выбрасывая уже пришедший ответ.
  Спрашивайте `TcpSock::ever_established()` — так делают `tcp_established`,
  `nc_echo` и определение «мертв до установления»; `state == Established` остался
  только в TLS, где полузакрытый сокет действительно не годится для ClientHello.
- TCP: `tcp_connect / tcp_connect_buffered / tcp_established / tcp_send_chunk / tcp_recv_chunk /
  tcp_rx_at_eof / tcp_close`.
  При приёме `TcpSock::append_received` продвигает `rcv_nxt` на число байт,
  поместившихся в буфер. Это правило общее для очередного сегмента и данных,
  пришедших раньше по сети и дождавшихся своей очереди. `acknowledge_stream`
  формирует ACK с текущими блоками SACK; момент отправки выбирает автомат TCP.
- UDP: `udp_open / udp_sendto / udp_recvfrom / udp_remove`; эфемерные порты 49152..=65535.
  `udp_next_len` подсматривает длину первой датаграммы, не снимая её (включая
  `Some(0)` для пустого пакета); compat-слой использует его для `FIONREAD`/`poll`.
  `udp_recvfrom` отдаёт целую датаграмму с адресом источника. При усечении
  `recvmsg` может вернуть полную длину по входному флагу `MSG_TRUNC`.
  Последний `InetUdp::drop` закрывает handle, поэтому DNS-запросы не оставляют
  эфемерные сокеты после close/dup/выхода потока.
- `resolve(hostname) -> Option<IpAddr>` — литералы сразу; затем **A первым, AAAA фоллбэк**
  (slirp отвечает AAAA, но не роутит v6 — регрессионный фикс); ретрансмит 100 мс, дедлайн ~700 мс.
- `ping(addr) -> Option<u64>`, `nc_echo(remote, payload)`, `udp_echo_enable(port)`,
  `tcp_echo_listen(port)`, `ip_config()`, `ip6_config()`, `dns_server()`.
- `wire`: `Mac`, `Ipv4Addr/Ipv4Cidr`, `Ipv6Addr/Ipv6Cidr` (RFC 5952 Display, v4-mapped,
  solicited-node, EUI-64), `IpAddr`, `IpEndpoint`; парсеры литералов; `checksum`;
  `tcp_parse` (опции 2/3/4/5, до 4 SACK-блоков), `tcp_build` (pseudo-header).
- `tcp::State` — полный набор из 11 состояний; `LISTEN_BACKLOG=16` half-open (SYN-flood cap).
- `http_fetch::FetchError::{NoNetwork, ConnectTimeout, Status, UnknownLength, Incomplete, ReadTimeout, Tls}`;
  `MAX_TOTAL=32 MiB` — потолок любой загрузки.

## Как работает

### RX-поток
`net_thread` → `poll()` → `NET.lock()` → `Stack::step()`:
0. Если канал ещё не выбран, `link::attach()` пытается найти RNDIS (e1000 выбирается при
   `init`); до появления канала шаг ничего не делает.
1. Дренаж RX-кадров активного канала (`link::recv`) в стековый буфер 2048; `input_frame`
   парсит Ethernet, фильтрует адресата (свой unicast / broadcast / 33:33 multicast; NIC
   в promiscuous), диспетчер по ethertype.
2. Старение соседей/фрагментов; разовый IPv6 Router Solicitation.
3. `DhcpClient::drive` (лизина применяется по ACK).
4. Таймаут DHCP → статический фоллбэк: e1000 — QEMU `10.0.2.15/24`, gw `10.0.2.2`
   (5 c); USB-RNDIS — телефонный `192.168.42.21/24`, gw `192.168.42.129` (15 c). Fallback
   применяется один раз и перекрывается пришедшим позже lease.
5. `TcpTable::poll_all` (TX/ретрансмиты) + demo echo-сервисы (порты UDP/TCP 7).

### TX-поток
Приложение → tcp/udp API → `ip::output` → выбор next-hop (broadcast/in-subnet/gateway;
v6: multicast MAC, link-local/on-link, RA-роутер; v6 на TX не фрагментируется) →
ARP/NDP lookup; не резолвится → парковка кадра + rate-limited запрос → `link::send`.
`arp`/`ip` не держат `Stack` и берут активный канал из отдельного локата `link.rs`, поэтому
отправка не может задедлочить сетевой лок.

### Интерфейс и счётчики для userspace

У стека один интерфейс с Linux-совместимым именем `eth0` (`net::IFACE_NAME`,
`net::iface_name()` — `Some`, только когда канал уже выбран). `net::iface_stats()` отдаёт
снимок `IfaceStats`: MAC, `cidr`/`gateway` (до DHCP — `None`), `running` (физический линк:
`STATUS.LU` у e1000, готовность RNDIS), MTU 1500 и счётчики `netstats::LinkCounters`.
Из него живут `/proc/net/dev` и ioctl `SIOCGIF*`; форматтеры не знают о драйверах.

Учёт кадров — в `Link::send`/`Link::recv` (`netstats::LINK`), то есть **после драйвера**:
считается кадр, который драйвер принял (`send` вернул ненулевой размер) или отдал
(`recv` вернул `Some(len)`), а не байты на проводе. Отброшенный кадр (`send` = 0) не
становится пакетом. Ошибки/потери приёма берутся из `usb_rndis::stats()` (у e1000
статистики нет — честные нули, а не выдуманные числа). Счётчики атомарные и без спинлока:
`Link::recv` вызывается из `Stack::step` под `NET`, и второй лок в этой вложенности ничего
не защищает.

### IPv4/IPv6
- IPv4: приём только своих/broadcast адресов; реассемблер ≤4 буферов, выравнивание 8 байт;
  диспетчер по proto на ICMP/UDP/TCP.
- IPv6: NDP/RA требуют **hop limit 255** и link-local источника (анти-спуфинг);
  SLAAC: глобальный адрес = prefix ‖ EUI-64 (prefix ≤ /64), + unsolicited NA.

### TCP
- Window scaling (RFC 7323, cap 14, только если оба SYN несут опцию), MSS-согласование
  (`MSS=1460`, peer-дефолт 536), SACK-Permitted + отправка/приём SACK-блоков.
- Reno: slow start + congestion avoidance, IW = 4·MSS, fast retransmit на 3 dup-ACK.
- RTO: Jacobson/Karels, Karn (ретранcмит отменяет RTT-сэмпл), backoff 300 мс → 30 c;
  `CONNECT_MAX_RETRIES=5`, `DATA_MAX_RETRIES=15`.
- Delayed ACK: каждые 2 сегмента + 16-тиковый tail guard; window-update ACK при освобождении
  ≥ rx_cap/4.
- Zero-window: persist-зонд **байта на snd_una** (зонд snd_nxt бы корраптил поток).
- RST-валидация (RFC 5961 упрощённо): слепые RST дропаются; out-of-order очередь `OOO_CAP=16`
  с генерацией dup-ACK+SACK; TIME-WAIT укорочен до 2 c.

### TLS-поток и большие потоки (issue #19)

`https_get` = `resolve → connect → TLS 1.3 handshake (fail-closed verify) → HTTP GET →
чтение тела по `Content-Length`. Между стеком и `embedded-tls` стоит `TlsTransport`:
каждый poll берёт `NET`, делает ровно один `Stack::step()`, дренирует rx / заливает tx и
возвращает `Pending`, НЕ удерживая лок; `block_on` переполливает один pinned future с
`sleep_ticks(1)` между poll'ами. Бюджет неактивности — 15 c, пере-взводится на каждом
перемещённом байте, поэтому медленный, но прогрессирующий трансфер не убивается, а
настоящая стойка превращается в `TimedOut`, а не в вечное молчание.

**Проверено: заявленная в #19 «детерминированная стойка embedded-tls на ~12 MiB» на
текущем стеке не воспроизводится.** Полный `Packages.gz` (`stable/main/amd64`) —
13 332 733 B — скачивается одним fetch'ем целиком; доказательство из serial-лога:

    Package_Fetcher(tls): stage=done host=deb.debian.org path=/debian/dists/stable/main/binary-amd64/Packages.gz
      body=13332733 raw_in=13357139 read_polls=1967 pending_polls=215 bytes_per_s=2134603

(`raw_in` > `body` — это TLS-записи/теги поверх тела плюс рукопожатие; ≈2.1 MB/s под
QEMU/TCG). Исторически стойка наблюдалась ещё на smoltcp-стеке; собственный TCP-стек
(`369c408`, 2026-08-24) и фикс «window-update ACK после чтения приложением» (x40,
`0fb66e5`) закрыли именно тот класс (окно/ack-фидбек), но живой харнесс с тех пор всё
равно ходил plain HTTP — поэтому старое утверждение перепечатывалось в доках, а не
перепроверялось.

**Регрессионный пин:** feature `lx_tlsbig` (`selftest_lx::run_tls_big_check`) — один
много-МБ HTTPS GET того же объекта, ДО фаз decompress/parse, печатает
`LXSELFTEST tls_big PASS (TLS 1.3; N bytes decrypted end to end)`. Живой `ppkg update`
(`lx_livetest`) идёт по HTTPS и сам отказывается стартовать при cleartext-конфиге
(`set_mirror` без схемы из общих констант `apt::DEFAULT_MIRROR_HOST/BASE` + проверка
`tls`/порт 443). Если стойка вернётся, watchdog печатает `stage=stall` со счётчиками и
снапшотом сокета (`state=… rx=…/… free=… adv_wnd=… wnd_update=… rcv_nxt=…`), т.е. сразу
называет слой: сокет (не растёт `raw_in`), транспорт (растут poll'ы, не растёт `raw_in`)
или record-слой (растут оба, не растёт тело).

### Сокеты для Linux-compat
`src/arch/x86_64/linux/inet_sock.rs`: `InetTcp` (ленивый слот до connect) и `InetUdp`
(`peer` выставляется connect(2) — так glibc resolver шлёт DNS). `parse_sockaddr_ep`
принимает `sockaddr_in`/`sockaddr_in6`, сворачивая `::ffff:a.b.c.d`. Блокирующие вызовы —
через `yield_current()`.

## Зависимости

- **От:** `drivers::pci`, `drivers::e1000`, `sync::spinlock`, `task::scheduler`,
  `arch::apic::TICK_HZ`, `security::entropy::secure_u64`; крейты `embedded-tls`,
  `embedded-io(-async)`, `rand_core` (только tls.rs).
- **На неё:** `inet_sock.rs` (AF_INET syscall'ы), `pkg::apt` + `pkg::install_fs`,
  `shell/commands/network.rs` (ping/nc/ifconfig), `shell/commands/packages.rs` (pkg), `selftest_lx.rs`, `boot.rs`.

## Грабли и безопасность

- **TLS**: аутентификация сервера включена fail-closed (цепочка → CA-бандл, SAN-hostname, validity + clock gate, `CertificateVerify`); отказ прерывает handshake, ветка «нет верификатора ⇒ пропустить проверку» недостижима. Рукопожатие **без** `Certificate`/`CertificateVerify` отвергает `https_get`: он требует, чтобы `VERIFIED_HANDSHAKES` сдвинулся за время handshake (без них верификатор не вызывается) — иначе пир мог дойти до `ApplicationData`, ни разу не пройдя проверку. Доверие ограничено **четырьмя пиннутыми корнями** (`ca_bundle.rs`: ISRG Root X1/X2, GTS R1/R4), поэтому HTTPS-зеркало вне этой выдачи отвергается (`ChainError::NoAnchor`) — лечится только перегенерацией бандла `tools/gen_ca_bundle.py`; якоря парсятся лениво один раз за загрузку (кэш `ANCHORS`), пустой набор логируется `warn!`. Не проверяются на этом слое: отзыв сертификатов (CRL/OCSP). Подписи метаданных Debian (OpenPGP) и digest'ы `.deb` проверяет `pkg::apt` уже поверх транспорта (`src/pkg/README.md`), поэтому HTTP-зеркало (`ppkg setmirror http://…`) неаутентифицировано по построению, но целостность его метаданных даёт та же подписанная цепочка.
  RNG (`KernelRng` над RDSEED/RDRAND) fail-closed. Диагностика верификатора — только `error!`-строки `Package_Fetcher(tls): stage=verify cause=…` (`InvalidCertificate` / `InvalidSignatureScheme` / `InvalidSignature`): собственные сообщения embedded-tls идут на уровне `debug!`, а фасад по умолчанию фильтрует всё выше `Info`. Отдельный `cause=InvalidCertificate` печатает сам `https_get`, когда handshake завершился, но счётчик аутентификаций не сдвинулся.
- ARP-обучение ограничено: unsolicited-ответы и чужие запросы кэш не наполняют.
- DNS transaction ID из `random_u32` (не из тиков — тиковые коллидировались), ответ обязан
  побайтово эхоить вопрос. DHCP xid регенерируется случайно.
- `udp.demux` дропает при полной очереди (ICMP port-unreachable нет — задокументированный gap);
  датаграммы режутся до 2048.
- Парсер v6 ext-заголовков bounds-check'ит (крафтеные пакеты раньше читали OOB).
- QEMU-допущения захардкожены: `10.0.2.15/2.2/2.3`. Для USB-RNDIS без DHCP-lease DNS
  не подставляется (QEMU-резолвер там чужой); HTTP по IP-литералу работает.
- Очереди RNDIS ограничены (64 кадра) и лежат вне `NET`: переполнение — потеря кадра,
  а не ожидание сетевого стека.
