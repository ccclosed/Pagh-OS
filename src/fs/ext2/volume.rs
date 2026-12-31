//! Геометрия тома, форматирование, распознавание и монтирование с восстановлением WAL.

use super::*;
use structs::JNL_MAGIC;

/// Features, которые реализует драйвер. Всё вне этих масок принадлежит
const FEATURE_INCOMPAT_SUPPORTED: u32 = 0x2; // FILETYPE
const FEATURE_RO_COMPAT_SUPPORTED: u32 = 0x1 | 0x2; // SPARSE_SUPER | LARGE_FILE
/// Compatible-фичи по определению игнорируемы, кроме одной: тому с
const FEATURE_COMPAT_UNSUPPORTED: u32 = 0x4; // HAS_JOURNAL

/// Блоки ФС, зарезервированные в конце устройства под журнал WAL: суперблок
const JOURNAL_RESERVE_BLOCKS: u64 = FMT_LOG_BLOCKS + 1;

/// Максимум блоков (и inode), которые описывает одна группа одним 4096-байтным
const MAX_GROUP_BLOCKS: u32 = (BS * 8) as u32;
const MAX_GROUP_INODES: u32 = (BS * 8) as u32;

/// Плотность inode: примерно один inode на столько байт ёмкости.
const BYTES_PER_INODE: u64 = 16 * 1024;

/// Нижняя граница числа inode, чтобы даже крошечная свежая ФС сохраняла
const MIN_INODES: u32 = 32;

impl Ext2Fs {
    /// Создаёт свежий маунтабельный на хосте образ ext2 плюс пустой журнал WAL.
    pub fn format(dev: Arc<dyn BlockDevice>) -> Result<(), FsError> {
        // Ёмкость устройства в 4-КиБ блоках ФС.
        let device_blocks = dev.sector_count() / SECTORS_PER_BLOCK;

        // Защита минимальной ёмкости (R7.4), рассчитана на одну малую группу.
        let min_inode_table_blocks = ((MIN_INODES as usize * INODE_SIZE) + BS - 1) / BS; // ceil
        let min_ext2_blocks = 4u64 + min_inode_table_blocks as u64 + 1 + 1;
        let min_layout_blocks = min_ext2_blocks + JOURNAL_RESERVE_BLOCKS;
        if device_blocks < min_layout_blocks {
            return Err(FsError::OutOfSpace);
        }

        // Регион ext2 = устройство минус резерв журнала WAL в хвосте.
        let data_blocks = device_blocks.saturating_sub(JOURNAL_RESERVE_BLOCKS);

        let bpg = MAX_GROUP_BLOCKS; // 32768 блоков (128 MiB) на группу
        let mut total_blocks = data_blocks.min(u32::MAX as u64) as u32;
        let mut groups = ((total_blocks as u64 + bpg as u64 - 1) / bpg as u64) as u32;

        let gd_size = core::mem::size_of::<Ext2GroupDesc>();
        let gd_blocks =
            |groups: u32| -> u32 { (((groups as usize * gd_size) + BS - 1) / BS) as u32 };

        // Плотность inode: один inode на BYTES_PER_INODE по региону, равномерно
        let inodes_per_block = (BS / INODE_SIZE) as u64;
        let scaled = (total_blocks as u64 * BS as u64) / BYTES_PER_INODE;
        let per_group = (scaled.max(MIN_INODES as u64) / groups as u64).max(inodes_per_block);
        let per_group =
            per_group.saturating_add(inodes_per_block - 1) / inodes_per_block * inodes_per_block;
        let ipg = per_group.min(MAX_GROUP_INODES as u64) as u32;
        let itb = ipg / (BS / INODE_SIZE) as u32; // блоков inode-таблицы/группу

        // Отбрасываем хвостовую группу, слишком малую для своих метаданных и
        loop {
            let base = (groups - 1) * bpg;
            let span = total_blocks - base;
            let meta_guess = 1 + gd_blocks(groups) + 2 + itb;
            if groups > 1 && span < meta_guess + 8 {
                groups -= 1;
                total_blocks = groups * bpg;
            } else {
                break;
            }
        }
        let gdb = gd_blocks(groups);
        let meta = 1 + gdb + 2 + itb; // число метаблоков на группу
        let total_inodes = groups * ipg;
        let reserved_inodes = EXT2_FIRST_INO - 1; // inode 1..=10 помечены занятыми

        // Корневой каталог: первый блок данных группы 0.
        let root_dir_block = meta;
        if total_blocks <= root_dir_block + 1 {
            return Err(FsError::OutOfSpace);
        }

        // Занятые блоки: метаданные каждой группы + корневой каталог в группе 0.
        let used_total = meta * groups + 1;
        if total_blocks <= used_total {
            return Err(FsError::OutOfSpace);
        }

        let sb = Ext2SuperBlock {
            s_inodes_count: total_inodes,
            s_blocks_count: total_blocks,
            s_r_blocks_count: 0,
            s_free_blocks_count: total_blocks - used_total,
            s_free_inodes_count: total_inodes - reserved_inodes,
            s_first_data_block: 0,
            s_log_block_size: 2,
            s_log_frag_size: 2,
            s_blocks_per_group: bpg,
            s_frags_per_group: bpg,
            s_inodes_per_group: ipg,
            s_mtime: 0,
            s_wtime: 0,
            s_mnt_count: 0,
            s_max_mnt_count: 0xFFFF,
            s_magic: EXT2_MAGIC,
            s_state: 1,
            s_errors: 1,
            s_minor_rev_level: 0,
            s_lastcheck: 0,
            s_checkinterval: 0,
            s_creator_os: 0,
            s_rev_level: 1,
            s_def_resuid: 0,
            s_def_resgid: 0,
            s_first_ino: EXT2_FIRST_INO,
            s_inode_size: INODE_SIZE as u16,
            s_block_group_nr: 0,
            s_feature_compat: 0,
            s_feature_incompat: 0,
            s_feature_ro_compat: 0,
            s_uuid: [0; 16],
            s_volume_name: [0; 16],
        };

        // Строим все групповые дескрипторы (GD-таблица реплицируется).
        let mut gds: Vec<Ext2GroupDesc> = Vec::with_capacity(groups as usize);
        for g in 0..groups {
            let base = g * bpg;
            let span = core::cmp::min(bpg, total_blocks - base);
            let used = if g == 0 { meta + 1 } else { meta }; // + корневой каталог
            gds.push(Ext2GroupDesc {
                bg_block_bitmap: base + 1 + gdb,
                bg_inode_bitmap: base + 1 + gdb + 1,
                bg_inode_table: base + 1 + gdb + 2,
                bg_free_blocks_count: (span - used) as u16,
                bg_free_inodes_count: if g == 0 {
                    (ipg - reserved_inodes) as u16
                } else {
                    ipg as u16
                },
                bg_used_dirs_count: if g == 0 { 1 } else { 0 },
                bg_pad: 0,
                bg_reserved: [0; 12],
            });
        }

        // Образ блока суперблока (SB @ байт 1024 первого блока группы).
        let mut sb_block = vec![0u8; BS];
        unsafe { write_struct(&mut sb_block[SUPERBLOCK_OFFSET..], &sb) };

        // Образ GD-таблицы (`gdb` блоков), реплицируется в каждую группу.
        let mut gd_table = vec![0u8; gdb as usize * BS];
        for (g, gd) in gds.iter().enumerate() {
            unsafe { write_struct(&mut gd_table[g * gd_size..], gd) };
        }

        let zero = vec![0u8; BS];
        for g in 0..groups {
            let base = g * bpg;
            let span = core::cmp::min(bpg, total_blocks - base);
            // Резерв SB + копия GD-таблицы в начале группы (группа 0: основная).
            Self::write_fs_block_direct(&*dev, base as u64, &sb_block)?;
            for i in 0..gdb {
                let src = &gd_table[i as usize * BS..(i as usize + 1) * BS];
                Self::write_fs_block_direct(&*dev, (base + 1 + i) as u64, src)?;
            }
            // Битмап блоков: заняты метаданные (+ корневой каталог в группе 0);
            let mut bbm = vec![0u8; BS];
            let used = if g == 0 { meta + 1 } else { meta };
            for b in 0..used {
                alloc::set_bit(&mut bbm, b);
            }
            for b in span..MAX_GROUP_BLOCKS {
                alloc::set_bit(&mut bbm, b);
            }
            Self::write_fs_block_direct(&*dev, gds[g as usize].bg_block_bitmap as u64, &bbm)?;
            // Битмап inode: группа 0 резервирует классические системные inode;
            let mut ibm = vec![0u8; BS];
            if g == 0 {
                for i in 0..reserved_inodes {
                    alloc::set_bit(&mut ibm, i);
                }
            }
            for i in ipg..MAX_GROUP_INODES {
                alloc::set_bit(&mut ibm, i);
            }
            Self::write_fs_block_direct(&*dev, gds[g as usize].bg_inode_bitmap as u64, &ibm)?;
            // Обнуляем inode-таблицу (data-блоки обнулять не нужно: битмапы
            for b in 0..itb {
                Self::write_fs_block_direct(
                    &*dev,
                    (gds[g as usize].bg_inode_table + b) as u64,
                    &zero,
                )?;
            }
        }

        // Блок данных корневого каталога с "." и "..".
        let mut root_block = vec![0u8; BS];
        dir::init_dot_entries(&mut root_block, EXT2_ROOT_INO, EXT2_ROOT_INO);
        Self::write_fs_block_direct(&*dev, root_dir_block as u64, &root_block)?;

        // Корневой inode (inode 2): каталог, размер = один блок.
        let mut root_inode = Ext2Inode::zeroed();
        root_inode.i_mode = S_IFDIR | 0o755;
        root_inode.i_links_count = 2; // "." и ".."
        root_inode.i_size = BS as u32;
        root_inode.i_blocks = (BS / 512) as u32;
        root_inode.i_block[0] = root_dir_block;

        let (rblock, roff) = inode_location(&sb, &gds, EXT2_ROOT_INO)?;
        let mut itbuf = vec![0u8; BS];
        unsafe { write_struct(&mut itbuf[roff..], &root_inode) };
        Self::write_fs_block_direct(&*dev, rblock, &itbuf)?;

        // Пустой журнал WAL в зарезервированной области после ext2.
        let area = Self::journal_area(&sb);
        Journal::format(&*dev, area)?;
        Ok(())
    }
}

// ─── монтирование ───────────────────────────────────────────────────────────

impl Ext2Fs {
    /// True, когда том несёт собственный суперблок журнала pagh.
    /// МАРКЕР ВЛАДЕНИЯ. Структурно валидный том ext2 — не доказательство, что
    pub fn is_pagh_volume(dev: &dyn BlockDevice) -> bool {
        let Ok((sb, _)) = Self::read_sb_gds(dev) else {
            return false;
        };
        let area = Self::journal_area(&sb);
        let mut buf = vec![0u8; BS];
        if dev
            .read_block(area.super_block * SECTORS_PER_BLOCK, &mut buf)
            .is_err()
        {
            return false;
        }
        match crate::fs::journal::load_journal_super(&buf) {
            Ok(js) => js.magic == JNL_MAGIC && js.log_blocks != 0,
            Err(_) => false,
        }
    }

    /// Идентичность тома для uevent: `(s_uuid, s_volume_name)`.
    /// вызывающий обязан выбрать fallback (label/capacity), а не выдумывать id.
    pub fn volume_identity(dev: &dyn BlockDevice) -> Option<([u8; 16], [u8; 16])> {
        let (sb, _) = Self::read_sb_gds(dev).ok()?;
        Some((sb.s_uuid, sb.s_volume_name))
    }

    /// Читает суперблок и полную таблицу групповых дескрипторов (по одному
    fn read_sb_gds(dev: &dyn BlockDevice) -> Result<(Ext2SuperBlock, Vec<Ext2GroupDesc>), FsError> {
        let mut b0 = vec![0u8; BS];
        dev.read_block(0, &mut b0).map_err(|_| FsError::IoError)?;
        let sb: Ext2SuperBlock = unsafe { read_struct(&b0[SUPERBLOCK_OFFSET..]) };
        if sb.s_magic != EXT2_MAGIC {
            return Err(FsError::BadSuperBlock);
        }
        // `s_magic` равен 0xEF53 у ext2, ext3 И ext4: это одно семейство, и
        if sb.s_feature_incompat & !FEATURE_INCOMPAT_SUPPORTED != 0
            || sb.s_feature_ro_compat & !FEATURE_RO_COMPAT_SUPPORTED != 0
            || sb.s_feature_compat & FEATURE_COMPAT_UNSUPPORTED != 0
        {
            crate::warn!(
                "ext2: refusing a foreign/ext4-style volume (incompat={:#x} ro={:#x} compat={:#x})",
                sb.s_feature_incompat,
                sb.s_feature_ro_compat,
                sb.s_feature_compat
            );
            return Err(FsError::Unsupported);
        }
        if (1024usize << sb.s_log_block_size) != BS {
            return Err(FsError::BadSuperBlock);
        }
        if sb.s_blocks_per_group == 0 || sb.s_inodes_per_group == 0 {
            return Err(FsError::BadSuperBlock);
        }
        // Rev >= 1 обязан объявлять разумный размер inode; иначе арифметика
        if sb.s_rev_level >= 1 {
            let isz = sb.s_inode_size as usize;
            if isz < INODE_SIZE || isz > BS || !isz.is_power_of_two() {
                return Err(FsError::BadSuperBlock);
            }
        }
        let span = sb.s_blocks_count.saturating_sub(sb.s_first_data_block);
        let groups = ((span as u64 + sb.s_blocks_per_group as u64 - 1)
            / sb.s_blocks_per_group as u64) as usize;
        if groups == 0 || groups > 65536 {
            return Err(FsError::BadSuperBlock);
        }
        // Счётчики на группу задают длину сканов битмапов
        if let Err(e) = bounds::validate_group_counts(
            sb.s_blocks_per_group,
            sb.s_inodes_per_group,
            sb.s_inodes_count,
            groups as u32,
        ) {
            crate::warn!(
                "ext2: refusing impossible superblock counts inodes={} per_group={} blocks_per_group={} groups={} ({:?})",
                sb.s_inodes_count,
                sb.s_inodes_per_group,
                sb.s_blocks_per_group,
                groups,
                e
            );
            return Err(FsError::Corrupt);
        }
        let gd_size = core::mem::size_of::<Ext2GroupDesc>();
        let mut gds = Vec::with_capacity(groups);
        let mut buf = vec![0u8; BS];
        let mut cached = u64::MAX;
        for g in 0..groups {
            let blk = 1 + (g * gd_size / BS) as u64;
            let off = (g * gd_size) % BS;
            if blk != cached {
                dev.read_block(blk * SECTORS_PER_BLOCK, &mut buf)
                    .map_err(|_| FsError::IoError)?;
                cached = blk;
            }
            gds.push(unsafe { read_struct::<Ext2GroupDesc>(&buf[off..]) });
        }
        Ok((sb, gds))
    }

    /// True, когда на устройстве структурно валидный суперблок ext2.
    pub fn has_valid_superblock(dev: &dyn BlockDevice) -> bool {
        Self::read_sb_gds(dev).is_ok()
    }

    /// Чинит устаревшие счётчики свободного места по авторитетным битмапам
    fn reconcile_free_counts(
        dev: &dyn BlockDevice,
        mut sb: Ext2SuperBlock,
        mut gds: Vec<Ext2GroupDesc>,
    ) -> Result<(Ext2SuperBlock, Vec<Ext2GroupDesc>), FsError> {
        let bpg = sb.s_blocks_per_group;
        let ipg = sb.s_inodes_per_group;
        let mut free_blocks_total = 0u32;
        let mut free_inodes_total = 0u32;
        let mut changed = false;
        for (g, gd) in gds.iter_mut().enumerate() {
            let base = sb.s_first_data_block + g as u32 * bpg;
            // `span`/`ispan` ограничивают скан битмапа и клампятся к ёмкости
            let span = core::cmp::min(bpg, sb.s_blocks_count.saturating_sub(base))
                .min(bounds::BITMAP_BITS);
            let mut bbm = vec![0u8; BS];
            dev.read_block(gd.bg_block_bitmap as u64 * SECTORS_PER_BLOCK, &mut bbm)
                .map_err(|_| FsError::IoError)?;
            let mut ibm = vec![0u8; BS];
            dev.read_block(gd.bg_inode_bitmap as u64 * SECTORS_PER_BLOCK, &mut ibm)
                .map_err(|_| FsError::IoError)?;
            let ispan = bounds::clamp_group_span(sb.s_inodes_count, ipg, g as u32);
            let free_b = span.saturating_sub(alloc::count_set_bits(&bbm, span));
            let free_i = ispan.saturating_sub(alloc::count_set_bits(&ibm, ispan));
            if gd.bg_free_blocks_count as u32 != free_b || gd.bg_free_inodes_count as u32 != free_i
            {
                gd.bg_free_blocks_count = free_b.min(u16::MAX as u32) as u16;
                gd.bg_free_inodes_count = free_i.min(u16::MAX as u32) as u16;
                changed = true;
            }
            free_blocks_total = free_blocks_total.saturating_add(free_b);
            free_inodes_total = free_inodes_total.saturating_add(free_i);
        }
        if sb.s_free_blocks_count != free_blocks_total
            || sb.s_free_inodes_count != free_inodes_total
        {
            sb.s_free_blocks_count = free_blocks_total;
            sb.s_free_inodes_count = free_inodes_total;
            changed = true;
        }
        if changed {
            let mut b0 = vec![0u8; BS];
            dev.read_block(0, &mut b0).map_err(|_| FsError::IoError)?;
            unsafe { write_struct(&mut b0[SUPERBLOCK_OFFSET..], &sb) };
            dev.write_block(0, &b0).map_err(|_| FsError::IoError)?;
            let gd_size = core::mem::size_of::<Ext2GroupDesc>();
            let table_blocks = ((gds.len() * gd_size) + BS - 1) / BS;
            for tb in 0..table_blocks {
                let blk = (1 + tb) as u64;
                let mut b = vec![0u8; BS];
                dev.read_block(blk * SECTORS_PER_BLOCK, &mut b)
                    .map_err(|_| FsError::IoError)?;
                for (g, gd) in gds.iter().enumerate() {
                    if g * gd_size / BS == tb {
                        unsafe { write_struct(&mut b[(g * gd_size) % BS..], gd) };
                    }
                }
                dev.write_block(blk * SECTORS_PER_BLOCK, &b)
                    .map_err(|_| FsError::IoError)?;
            }
        }
        Ok((sb, gds))
    }

    /// Монтирует ФС: валидирует суперблок, восстанавливает журнал, затем строит
    pub fn mount_fs(dev: Arc<dyn BlockDevice>) -> Result<Arc<Ext2Fs>, FsError> {
        // 1. Валидация суперблока + размера блока.
        let (sb, _gds) = Self::read_sb_gds(&*dev)?;

        // 2. Восстановление журнала ДО построения корня (реплей коммитов).
        let area = Self::journal_area(&sb);
        let mut journal = Journal::open(dev.clone(), area)?;
        journal.recover()?;

        // 3. Перечитываем метаданные после реплея, затем чиним устаревшие
        let (sb, gds) = Self::read_sb_gds(&*dev)?;
        let (sb, gds) = Self::reconcile_free_counts(&*dev, sb, gds)?;

        Ok(Arc::new(Ext2Fs {
            dev,
            inner: Spinlock::new(Ext2Inner { sb, gds }),
            journal: Mutex::new(journal),
            tx_lock: Mutex::new(ImageCache::new()),
            shared: Spinlock::new(BTreeMap::new()),
            metadata: Spinlock::new(MetadataCache::default()),
        }))
    }

    /// Монтирует и возвращает корневой `VfsNode` каталога (точка входа).
    pub fn mount(dev: Arc<dyn BlockDevice>) -> Result<Arc<dyn VfsNode>, FsError> {
        let fs = Self::mount_fs(dev)?;
        Ok(fs.root_node())
    }
}
