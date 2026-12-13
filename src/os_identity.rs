//! Идентичность ОС: как Pagh-OS называет себя в стандартных интерфейсах.

use alloc::vec::Vec;

/// Каноническое имя ОС в `/etc/os-release` (`NAME=`).
pub const OS_NAME: &str = "Pagh-OS";

/// Машинный идентификатор ОС в `/etc/os-release` (`ID=`).
pub const OS_ID: &str = "pagh";

/// Архитектура в `/etc/os-release` (`ARCH=`).
pub const OS_ARCH: &str = "x86_64";

/// `uname(2).sysname`: Linux-совместимое UTS-имя, не имя ОС.
pub const UTS_SYSNAME: &str = "Linux";

/// `uname(2).nodename`; совпадает с `/proc/sys/kernel/hostname`.
pub const UTS_NODENAME: &str = "pagh";

/// `uname(2).release`: строка ABI-совместимости, не версия ОС.
pub const UTS_RELEASE: &str = "6.1.0-pagh";

/// `uname(2).version`: фиксированный build-тег.
pub const UTS_VERSION: &str = "#1 pagh compat";

/// `uname(2).machine`.
pub const UTS_MACHINE: &str = "x86_64";

/// `uname(2).domainname`: в pagh нет NIS-домена.
pub const UTS_DOMAINNAME: &str = "(none)";

/// Версия `VERSION`/`PRETTY_NAME` в уже существующем `/etc/os-release`
pub fn is_canonical_os_release(existing: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(existing) else {
        return false;
    };
    let mut named = false;
    let mut identified = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        named |= line == "NAME=\"Pagh-OS\"" || line == "NAME=Pagh-OS";
        identified |= line == "ID=pagh";
    }
    named && identified
}

/// Отрендерить `/etc/os-release` для версии `version`.
pub fn format_os_release(version: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(b"NAME=\"");
    out.extend_from_slice(OS_NAME.as_bytes());
    out.extend_from_slice(b"\"\nID=");
    out.extend_from_slice(OS_ID.as_bytes());
    out.extend_from_slice(b"\nVERSION=\"");
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\"\nVERSION_ID=\"");
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\"\nPRETTY_NAME=\"");
    out.extend_from_slice(OS_NAME.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\"\nARCH=");
    out.extend_from_slice(OS_ARCH.as_bytes());
    out.push(b'\n');
    out
}

/// Отрендерить `/etc/pagh-release` — зеркало идентичности для человека и
pub fn format_pagh_release(version: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(b"NAME=\"");
    out.extend_from_slice(OS_NAME.as_bytes());
    out.extend_from_slice(b"\"\nID=");
    out.extend_from_slice(OS_ID.as_bytes());
    out.extend_from_slice(b"\nVERSION=\"");
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\"\nARCH=");
    out.extend_from_slice(OS_ARCH.as_bytes());
    out.push(b'\n');
    out
}

/// Гостевой путь конфигурации `fastfetch` (стандартный системный config-dir).
pub const FASTFETCH_CONFIG_PATH: &str = "/etc/fastfetch/config.jsonc";

/// Гостевой путь ASCII-логотипа Pagh, на который ссылается
pub const FASTFETCH_LOGO_PATH: &str = "/etc/fastfetch/pagh-logo.txt";

/// Системная конфигурация `fastfetch`: идентичность Pagh-OS вместо
/// Что фиксируется (и почему):
pub const FASTFETCH_CONFIG: &[u8] = br#"{
    "$schema": "https://github.com/fastfetch-cli/fastfetch/raw/dev/doc/json_schema.json",
    "logo": {
        "type": "file",
        "source": "/etc/fastfetch/pagh-logo.txt",
        "padding": { "top": 1, "left": 2, "right": 6 },
        "color": { "1": "light_cyan" }
    },
    "display": {
        "color": { "keys": "light_cyan" }
    },
    "modules": [
        "title",
        "os",
        { "type": "kernel", "format": "Pagh-OS {release}" },
        "uptime",
        "cpu",
        "memory",
        "disk",
        "break",
        "colors"
    ]
}
"#;

/// ASCII-логотип Pagh-OS для `fastfetch` — слово `PAGH` в стиле figlet
pub const FASTFETCH_LOGO: &[u8] = br#" ____       _       ____   _   _
|  _ \     / \     / ___| | | | |
| |_) |   / _ \   | |  _  | |_| |
|  __/   / ___ \  | |_| | |  _  |
|_|     /_/   \_\  \____| |_| |_|
"#;

/// Отрендерить `/etc/motd` первого boot'а.
pub fn format_motd(version: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(OS_NAME.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(
        b"\nType 'help' to list commands. Network apt and nano+ are available.\n",
    );
    out
}
