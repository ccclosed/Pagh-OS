//! Чистая политика USB `mount(2)`: точка монтирования, тип ФС и флаги.

/// Поддерживаемый тип ФС в USB mount path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filesystem {
    Ext2,
    Fat32,
    Iso9660,
    Exfat,
}

/// Решение политики монтирования без доступа к устройству или VFS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MountPlan {
    pub filesystem: Filesystem,
    pub fs_name: &'static str,
    pub read_only: bool,
}

/// Ошибка проверки mount-аргументов.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyError {
    Invalid,
    ReadOnly,
}

/// Единственный поддерживаемый mount-флаг: Linux `MS_RDONLY`.
pub const MS_RDONLY: u64 = 1;

/// Разрешить только имена зарегистрируемого USB storage формата и их точные
/// mount targets: `/usbN` либо `/usbNpM`.
pub fn valid_usb_mount_path(source: &str, target: &str) -> bool {
    if target.strip_prefix('/') != Some(source) {
        return false;
    }
    let Some(name) = source.strip_prefix("usb") else {
        return false;
    };
    match name.split_once('p') {
        Some((device, partition)) => {
            !partition.contains('p')
                && valid_decimal(device, true)
                && valid_decimal(partition, false)
        }
        None => valid_decimal(name, true),
    }
}

/// Выбрать filesystem API и зафиксировать её режим монтирования.
pub fn select(
    source: &str,
    target: &str,
    fstype: &str,
    flags: u64,
) -> Result<MountPlan, PolicyError> {
    if !valid_usb_mount_path(source, target) {
        return Err(PolicyError::Invalid);
    }

    let plan = match fstype {
        "ext2" if flags == 0 => MountPlan {
            filesystem: Filesystem::Ext2,
            fs_name: "ext2",
            read_only: false,
        },
        "ext2" => return Err(PolicyError::Invalid),
        "vfat" | "fat32" => readonly_plan(Filesystem::Fat32, "vfat", flags)?,
        "iso9660" => readonly_plan(Filesystem::Iso9660, "iso9660", flags)?,
        "exfat" => readonly_plan(Filesystem::Exfat, "exfat", flags)?,
        _ => return Err(PolicyError::Invalid),
    };
    Ok(plan)
}

fn readonly_plan(
    filesystem: Filesystem,
    fs_name: &'static str,
    flags: u64,
) -> Result<MountPlan, PolicyError> {
    if flags == 0 {
        return Err(PolicyError::ReadOnly);
    }
    if flags != MS_RDONLY {
        return Err(PolicyError::Invalid);
    }
    Ok(MountPlan {
        filesystem,
        fs_name,
        read_only: true,
    })
}

fn valid_decimal(value: &str, allow_zero: bool) -> bool {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return false;
    }
    match value.parse::<u32>() {
        Ok(number) => number <= 999_999 && (allow_zero || number != 0),
        Err(_) => false,
    }
}
