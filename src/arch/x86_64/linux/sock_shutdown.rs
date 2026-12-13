//! Чистая политика `shutdown(2)` (nr 48).
//! решения, которые обязаны совпадать с Linux, сведены здесь, чтобы их можно

use super::errno::Errno;

/// `SHUT_RD` — закрыть читающую половину.
pub const SHUT_RD: u64 = 0;
/// `SHUT_WR` — закрыть пишущую половину.
pub const SHUT_WR: u64 = 1;
/// `SHUT_RDWR` — обе половины.
pub const SHUT_RDWR: u64 = 2;

/// Проверенный аргумент `how` из `shutdown(2)`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    /// `SHUT_RD`: дальше читать нельзя (`recv` → 0).
    Read,
    /// `SHUT_WR`: дальше писать нельзя (пир видит EOF, своя запись → `EPIPE`).
    Write,
    /// `SHUT_RDWR`: обе половины.
    Both,
}

impl How {
    /// Разобрать сырой `how`. Всё, кроме 0/1/2, — `EINVAL` (Linux проверяет
    pub fn parse(how: u64) -> Result<How, Errno> {
        match how {
            SHUT_RD => Ok(How::Read),
            SHUT_WR => Ok(How::Write),
            SHUT_RDWR => Ok(How::Both),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Закрывает ли это вызывающую читающую половину?
    pub fn shuts_read(self) -> bool {
        matches!(self, How::Read | How::Both)
    }

    /// Закрывает ли это вызывающую пишущую половину?
    pub fn shuts_write(self) -> bool {
        matches!(self, How::Write | How::Both)
    }
}

/// К чему свёлся дескриптор. Имена называют только то, что решает политику:
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FdKind {
    /// Дескриптора нет в таблице — `EBADF`.
    Absent,
    /// Валидный дескриптор, который не сокет: файл, каталог, pipe, консоль,
    NotSocket,
    /// Подключённый AF_UNIX `SOCK_STREAM` (socketpair, connect, accept).
    UnixConnected,
    /// AF_UNIX без соединения: несвязанный или слушающий. Linux отвечает
    UnixUnconnected,
    /// AF_INET TCP в состоянии ESTABLISHED.
    TcpConnected,
    /// TCP до `connect` (или после полного `close`) — `ENOTCONN`.
    TcpUnconnected,
    /// AF_INET UDP: `udp_shutdown` половинного закрытия не умеет — `ENOTCONN`.
    Udp,
}

/// Что именно закрыть у вызывающего сокета.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Закрывать нечего: AF_UNIX без соединения. Успех без последствий.
    Noop,
    /// Подключённая AF_UNIX-пара: выставить флаги на очередях направлений.
    Unix {
        /// Читающая половина (последующие `recv` → `Ok(0)`).
        read: bool,
        /// Пишущая половина (пир видит EOF, своя запись → `EPIPE`).
        write: bool,
    },
    /// TCP ESTABLISHED: закрыть направления в собственном стеке.
    Tcp {
        /// Приём закрыт: последующие `recv` → `Ok(0)`, входящие байты
        read: bool,
        /// Передача закрыта: FIN после слива TX, собственная запись → `EPIPE`.
        write: bool,
    },
}

/// Решить `shutdown(fd, how)` в порядке Linux: дескриптор → вид → `how` →
pub fn plan(kind: FdKind, how: u64) -> Result<Action, Errno> {
    // Порядок проверок несёт смысл: не-сокет с мусорным `how` — это `ENOTSOCK`,
    match kind {
        FdKind::Absent => return Err(Errno::EBADF),
        FdKind::NotSocket => return Err(Errno::ENOTSOCK),
        _ => {}
    }
    let how = How::parse(how)?;
    match kind {
        FdKind::UnixConnected => Ok(Action::Unix {
            read: how.shuts_read(),
            write: how.shuts_write(),
        }),
        FdKind::UnixUnconnected => Ok(Action::Noop),
        FdKind::TcpConnected => Ok(Action::Tcp {
            read: how.shuts_read(),
            write: how.shuts_write(),
        }),
        FdKind::TcpUnconnected | FdKind::Udp => Err(Errno::ENOTCONN),
        // Отвергнуто первым match'ем выше.
        FdKind::Absent => Err(Errno::EBADF),
        FdKind::NotSocket => Err(Errno::ENOTSOCK),
    }
}

/// Читает ли конец очереди EOF, когда данных в ней нет?
pub fn read_at_eof(writers: usize, read_shut: bool, write_shut: bool) -> bool {
    read_shut || write_shut || writers == 0
}

/// Готов ли конец очереди сообщить `POLLIN`/`EPOLLIN`?
pub fn read_ready(has_data: bool, writers: usize, read_shut: bool, write_shut: bool) -> bool {
    has_data || read_at_eof(writers, read_shut, write_shut)
}

/// Можно ли ещё писать в эту очередь? `false` — `EPIPE`.
pub fn write_alive(readers: usize, read_shut: bool, write_shut: bool) -> bool {
    !read_shut && !write_shut && readers > 0
}

/// Готов ли конец очереди сообщить `POLLOUT`/`EPOLLOUT`?
pub fn write_ready(readers: usize, read_shut: bool, write_shut: bool, has_room: bool) -> bool {
    write_alive(readers, read_shut, write_shut) && has_room
}
