//! Подсистема файловых систем хранения.

pub mod device;
pub mod exfat;
pub mod ext2;
pub mod fat32;
pub mod format_policy;
pub mod identify;
pub mod iso9660;
pub mod journal;
pub mod mount;
pub mod mount_choice;
mod readonly;

/// Ошибки подсистемы файловых систем.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// Суперблок ext2 на диске отсутствует/невалиден (`s_magic != 0xEF53`) или
    BadSuperBlock,
    /// Магия суперблока журнала WAL не прошла проверку.
    BadJournal,
    /// Том — ФС, в которую драйвер писать не должен (features уровня ext3/ext4
    Unsupported,
    /// В битмапе (блоков или inode) не осталось свободного бита.
    OutOfSpace,
    /// Компонент пути / inode / запись каталога не найдены.
    NotFound,
    /// Запись с таким именем уже существует в каталоге.
    AlreadyExists,
    /// Блочное устройство вернуло ошибку.
    IoError,
    /// Имя записи каталога длиннее 255 байт.
    NameTooLong,
    /// Нарушен структурный инвариант (испорченное/выходящее за границы поле).
    Corrupt,
    /// Запись превысила бы 32-битный предел `i_size`, заданный форматом.
    FileTooBig,
}
