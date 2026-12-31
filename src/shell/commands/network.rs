//! Интерфейсы и диагностические сетевые команды.

use super::{shell_print_bytes, shell_println, ShellCtx, String};

/// `ifconfig`: показать конфигурацию сетевого интерфейса.
pub(in crate::shell) fn cmd_ifconfig(_ctx: &mut ShellCtx, _args: &[&str]) {
    match crate::net::ip_config() {
        Some(cfg) => {
            let m = cfg.mac.0;
            shell_println(&alloc::format!("eth0  inet {}", cfg.addr));
            shell_println(&alloc::format!("      gateway {}", cfg.gateway));
            if let Some(v6) = crate::net::ip6_config() {
                shell_println(&alloc::format!("      inet6 {}", v6.addr));
            }
            if let Some(gw6) = crate::net::ip6_gateway() {
                shell_println(&alloc::format!("      gateway6 {} (link-local)", gw6));
            }
            shell_println(&alloc::format!(
                "      ether {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0],
                m[1],
                m[2],
                m[3],
                m[4],
                m[5]
            ));
        }
        None => shell_println("ifconfig: no interface"),
    }
}

/// `ping <ip>`: послать один ICMP echo-запрос (v4 или v6) и напечатать RTT.
pub(in crate::shell) fn cmd_ping(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.is_empty() {
        shell_println("usage: ping <ip|ipv6>");
        return;
    }
    let ip = match crate::net::wire::parse_ip_literal(args[0]) {
        Some(ip) => ip,
        None => {
            shell_println("ping: invalid IP address");
            return;
        }
    };
    shell_println(&alloc::format!("ping: sending echo request to {} ...", ip));
    match crate::net::ping(ip) {
        Some(rtt_ticks) => {
            let ms = rtt_ticks * 1000 / crate::arch::x86_64::apic::TICK_HZ as u64;
            shell_println(&alloc::format!("ping: reply from {} in {} ms", ip, ms));
        }
        None => shell_println("ping: no reply (timeout)"),
    }
}

/// `nc <ip> <port> [text]` (R15.2, R15.3): открыть TCP-соединение с endpoint и
pub(in crate::shell) fn cmd_nc(_ctx: &mut ShellCtx, args: &[&str]) {
    if args.len() < 2 {
        shell_println("usage: nc <ip> <port> [text]");
        return;
    }

    let ip = match crate::net::wire::parse_ip_literal(args[0]) {
        Some(ip) => ip,
        None => {
            shell_println("nc: invalid IP address");
            return;
        }
    };
    let port: u16 = match args[1].parse() {
        Ok(p) => p,
        Err(_) => {
            shell_println("nc: invalid port");
            return;
        }
    };

    // Payload: остальные аргументы, соединённые, или тестовая строка по умолчанию.
    let payload: String = if args.len() > 2 {
        args[2..].join(" ")
    } else {
        String::from("pagh-nc-test")
    };

    let remote = crate::net::IpEndpoint::new(ip, port);

    shell_println(&alloc::format!(
        "nc: connecting to {}:{} ...",
        args[0],
        port
    ));

    match crate::net::nc_echo(remote, payload.as_bytes()) {
        crate::net::NcResult::Echoed(bytes) => {
            if bytes.is_empty() {
                shell_println("nc: connected, no data echoed back");
            } else {
                shell_println(&alloc::format!("nc: echoed {} bytes:", bytes.len()));
                shell_print_bytes(&bytes);
                crate::kprintln!();
                crate::fb_println!();
            }
        }
        crate::net::NcResult::Failed => {
            shell_println("nc: connection failed");
        }
    }
}
