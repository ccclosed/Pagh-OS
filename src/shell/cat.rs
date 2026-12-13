// shell/cat.rs — чистое потоковое ядро команды `cat`

/// Кап байт: `cat` не должен крутиться вечно на бесконечном устройстве.
pub(crate) const MAX_BYTES: u64 = 64 * 1024;

/// Размер запроса на чтение. Мал намеренно: весь смысл streaming в том, что
const CHUNK: usize = 256;

/// Что сделал один вызов [`stream`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Streamed {
    /// Байты файла, выведенные (смещение, на котором поток остановился).
    pub bytes: u64,
    /// Был ли добавлен завершающий `\n`, потому что последний выведенный байт
    pub newline_added: bool,
    /// Чтение вернуло ошибку после `bytes` выведенных байт.
    pub read_failed: bool,
}

/// Вывести файл через `write` до EOF / [`MAX_BYTES`] / ошибки чтения, затем
/// байты по порядку. Контракт точный, чтобы тест мог его проверить:
pub(crate) fn stream<R, W>(mut read: R, mut write: W) -> Streamed
where
    R: FnMut(u64, &mut [u8]) -> Result<usize, ()>,
    W: FnMut(&[u8]),
{
    let mut buf = [0u8; CHUNK];
    let mut bytes: u64 = 0;
    let mut last: Option<u8> = None;
    let mut read_failed = false;
    while bytes < MAX_BYTES {
        // Никогда не просить больше, чем позволяет кап, чтобы кап был точным.
        let want = ((MAX_BYTES - bytes).min(CHUNK as u64)) as usize;
        match read(bytes, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => {
                // Защитно: сломанный `read` не должен индексировать за пределы запроса.
                let n = n.min(want);
                if n == 0 {
                    break;
                }
                write(&buf[..n]);
                last = Some(buf[n - 1]);
                bytes += n as u64;
            }
            Err(()) => {
                read_failed = true;
                break;
            }
        }
    }
    let newline_added = matches!(last, Some(b) if b != b'\n');
    if newline_added {
        write(b"\n");
    }
    Streamed {
        bytes,
        newline_added,
        read_failed,
    }
}
