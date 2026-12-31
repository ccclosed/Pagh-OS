//! Совместимый контракт блочного устройства и чистая проверка диапазонов.

/// Размер адресной единицы старого `BlockDevice` API.
pub const LEGACY_SECTOR_SIZE: usize = 512;

/// Прежний размер порции последовательного чтения ext2.
pub const DEFAULT_SEQUENTIAL_READ_BYTES: usize = 128 * 1024;

/// Геометрия, видимая через блочный API.
///
/// Адресация остаётся в единицах по 512 байт даже для устройств с более крупным
/// физическим LBA. `sector_count == 0` означает, что ёмкость неизвестна.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockGeometry {
    pub sector_size_bytes: u32,
    pub sector_count: u64,
}

impl BlockGeometry {
    /// Геометрия старого API с секторами по 512 байт.
    pub const fn legacy(sector_count: u64) -> Self {
        Self {
            sector_size_bytes: LEGACY_SECTOR_SIZE as u32,
            sector_count,
        }
    }

    /// Неизвестная ёмкость в единицах совместимого API.
    pub const fn unknown() -> Self {
        Self::legacy(0)
    }
}

/// Ошибки типизированного блочного API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// Драйвер или устройство сообщили об ошибке ввода-вывода.
    Io,
    /// Параметры запроса или сообщённая геометрия недопустимы.
    InvalidInput,
    /// Геометрия несовместима с 512-байтной адресацией API.
    InvalidGeometry,
    /// Диапазон выходит за известную ёмкость устройства.
    OutOfBounds,
    /// Арифметика смещения или размера переполнилась.
    Overflow,
    /// Устройство отключено или больше недоступно.
    DeviceDead,
    /// Устройство доступно только для чтения.
    ReadOnly,
    /// Операция не поддерживается драйвером.
    Unsupported,
    /// Драйвер передал меньше байт, чем запросил вызывающий код.
    ShortTransfer { expected: usize, actual: usize },
    /// Драйвер сообщил о передаче большего числа байт, чем было запрошено.
    OverTransfer { expected: usize, actual: usize },
}

/// Проверяет секторный диапазон до вызова драйвера.
pub fn validate_sector_range(
    geometry: BlockGeometry,
    is_dead: bool,
    is_read_only: bool,
    write: bool,
    sector: u64,
    byte_len: usize,
) -> Result<(), BlockError> {
    if is_dead {
        return Err(BlockError::DeviceDead);
    }
    if write && is_read_only {
        return Err(BlockError::ReadOnly);
    }
    validate_geometry(geometry)?;

    let byte_len = u64::try_from(byte_len).map_err(|_| BlockError::Overflow)?;
    let sector_bytes = LEGACY_SECTOR_SIZE as u64;
    let tail = if byte_len % sector_bytes == 0 { 0 } else { 1 };
    let sectors = (byte_len / sector_bytes)
        .checked_add(tail)
        .ok_or(BlockError::Overflow)?;
    validate_sector_count(geometry, sector, sectors)
}

/// Проверяет диапазон, заданный явно числом секторов.
pub fn validate_sector_count(
    geometry: BlockGeometry,
    sector: u64,
    sectors: u64,
) -> Result<(), BlockError> {
    validate_geometry(geometry)?;
    let end = sector.checked_add(sectors).ok_or(BlockError::Overflow)?;
    if geometry.sector_count != 0 && end > geometry.sector_count {
        return Err(BlockError::OutOfBounds);
    }
    Ok(())
}

/// Преобразует секторное смещение раздела в абсолютный адрес родителя.
pub fn translate_partition_range(
    partition_start: u64,
    partition_sectors: u64,
    sector: u64,
    byte_len: usize,
) -> Result<u64, BlockError> {
    let byte_len = u64::try_from(byte_len).map_err(|_| BlockError::Overflow)?;
    let sector_bytes = LEGACY_SECTOR_SIZE as u64;
    let tail = if byte_len % sector_bytes == 0 { 0 } else { 1 };
    let sectors = (byte_len / sector_bytes)
        .checked_add(tail)
        .ok_or(BlockError::Overflow)?;
    let end = sector.checked_add(sectors).ok_or(BlockError::Overflow)?;
    if end > partition_sectors {
        return Err(BlockError::OutOfBounds);
    }
    partition_start
        .checked_add(sector)
        .ok_or(BlockError::Overflow)
}

/// Проверяет байтовый диапазон, включая частичные сектора.
pub fn validate_byte_range(
    geometry: BlockGeometry,
    is_dead: bool,
    offset: u64,
    byte_len: usize,
) -> Result<u64, BlockError> {
    if is_dead {
        return Err(BlockError::DeviceDead);
    }
    validate_geometry(geometry)?;
    let byte_len = u64::try_from(byte_len).map_err(|_| BlockError::Overflow)?;
    let end = offset.checked_add(byte_len).ok_or(BlockError::Overflow)?;

    if geometry.sector_count != 0 {
        let capacity = geometry
            .sector_count
            .checked_mul(LEGACY_SECTOR_SIZE as u64)
            .ok_or(BlockError::Overflow)?;
        if offset > capacity || end > capacity {
            return Err(BlockError::OutOfBounds);
        }
    }
    Ok(end)
}

/// Одна часть байтового чтения, ограниченная границей сектора.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadChunk {
    pub sector: u64,
    pub sector_offset: usize,
    pub byte_len: usize,
}

/// Планирует кусок чтения, не пересекающий границу 512-байтного сектора.
pub fn plan_read_chunk(offset: u64, remaining: usize) -> Result<ReadChunk, BlockError> {
    if remaining == 0 {
        return Err(BlockError::InvalidInput);
    }
    let sector = offset / LEGACY_SECTOR_SIZE as u64;
    let sector_offset = (offset % LEGACY_SECTOR_SIZE as u64) as usize;
    let byte_len = remaining.min(LEGACY_SECTOR_SIZE - sector_offset);
    Ok(ReadChunk {
        sector,
        sector_offset,
        byte_len,
    })
}

/// Сверяет результат legacy-драйвера с точным размером запроса.
pub fn check_transfer_result(expected: usize, result: Result<usize, ()>) -> Result<(), BlockError> {
    match result {
        Ok(actual) if actual == expected => Ok(()),
        Ok(actual) if actual < expected => Err(BlockError::ShortTransfer { expected, actual }),
        Ok(actual) => Err(BlockError::OverTransfer { expected, actual }),
        Err(()) => Err(BlockError::Io),
    }
}

fn validate_geometry(geometry: BlockGeometry) -> Result<(), BlockError> {
    if geometry.sector_size_bytes != LEGACY_SECTOR_SIZE as u32 {
        return Err(BlockError::InvalidGeometry);
    }
    Ok(())
}

/// Совместимый трейт блочного устройства.
///
/// Методы `read_block`, `write_block`, `sector_count`, `flush` и `is_dead`
/// сохраняют прежнюю сигнатуру для существующих драйверов. Новые вызывающие
/// стороны используют типизированные точные операции ниже.
pub trait BlockDevice: Send + Sync {
    fn name(&self) -> &str;
    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()>;
    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()>;

    /// Рекомендуемая длина одного последовательного чтения в начало `buf`.
    /// Может зависеть от физической раскладки буфера. Результат не больше
    /// `buf.len()`; вызывающий может округлить его вниз до целого блока ФС.
    fn sequential_read_len(&self, buf: &[u8]) -> usize {
        buf.len().min(DEFAULT_SEQUENTIAL_READ_BYTES)
    }

    /// Ёмкость в 512-байтных секторах; ноль означает «неизвестно».
    fn sector_count(&self) -> u64 {
        0
    }

    /// Геометрия совместимой 512-байтной адресации.
    fn geometry(&self) -> BlockGeometry {
        BlockGeometry::legacy(self.sector_count())
    }

    /// Устройство запрещает запись.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Записывает грязный кэш устройства на стабильный носитель.
    fn flush(&self) -> Result<(), ()> {
        Ok(())
    }

    /// Устройство физически исчезло или перестало быть доступным.
    fn is_dead(&self) -> bool {
        false
    }

    /// Читает ровно весь буфер по адресу в legacy-секторах.
    fn read_exact(&self, sector: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        validate_sector_range(
            self.geometry(),
            self.is_dead(),
            false,
            false,
            sector,
            buf.len(),
        )?;
        if buf.is_empty() {
            return Ok(());
        }
        check_transfer_result(buf.len(), self.read_block(sector, buf))
    }

    /// Записывает ровно весь буфер по адресу в legacy-секторах.
    fn write_exact(&self, sector: u64, buf: &[u8]) -> Result<(), BlockError> {
        validate_sector_range(
            self.geometry(),
            self.is_dead(),
            self.is_read_only(),
            true,
            sector,
            buf.len(),
        )?;
        if buf.is_empty() {
            return Ok(());
        }
        check_transfer_result(buf.len(), self.write_block(sector, buf))
    }

    /// Flush с типизированной ошибкой и явной проверкой отключённого устройства.
    fn flush_checked(&self) -> Result<(), BlockError> {
        if self.is_dead() {
            return Err(BlockError::DeviceDead);
        }
        self.flush().map_err(|_| BlockError::Io)
    }

    /// Освобождает диапазон секторов, если драйвер поддерживает discard.
    fn discard(&self, sector: u64, sectors: u64) -> Result<(), BlockError> {
        if self.is_dead() {
            return Err(BlockError::DeviceDead);
        }
        if self.is_read_only() {
            return Err(BlockError::ReadOnly);
        }
        validate_sector_count(self.geometry(), sector, sectors)?;
        Err(BlockError::Unsupported)
    }

    /// Записывает нули в диапазон секторов, если драйвер поддерживает операцию.
    fn write_zeroes(&self, sector: u64, sectors: u64) -> Result<(), BlockError> {
        if self.is_dead() {
            return Err(BlockError::DeviceDead);
        }
        if self.is_read_only() {
            return Err(BlockError::ReadOnly);
        }
        validate_sector_count(self.geometry(), sector, sectors)?;
        Err(BlockError::Unsupported)
    }
}
