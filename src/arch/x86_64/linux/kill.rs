//! Чистое декодирование аргументов `kill(2)`, классификация цели и матрица
//! кодогенератор вызывающего. Linux усекает C-аргументы, и мы обязаны так же:
//! | `pid == INT_MIN` | `-INT_MIN` переполняется, поэтому Linux даёт | `ESRCH` (НЕ `EINVAL`) |
//! всю рассылку в `EPERM`. Обработчик снимает креденшелы из compat-реестра;
#![allow(dead_code)]

use super::errno::Errno;

/// Наибольший валидный номер сигнала (`_NSIG - 1` в Linux x86_64).
pub const NSIG_MAX: i64 = 64;
/// `INT_MIN`: `kill(INT_MIN, sig)` в Linux переполняет `-pid` и возвращает
pub const INT_MIN: i64 = i32::MIN as i64;
/// `init` (pid 1) исключён из широковещательного `kill(-1, ...)` (man7 kill(2)
pub const INIT_PID: u64 = 1;

/// `pid_t pid` в том виде, как его видит ядро: усечь до 32 бит, затем расширить
#[inline]
pub const fn decode_pid(raw: u64) -> i64 {
    (raw as u32) as i32 as i64
}

/// `int sig` в том виде, как его видит ядро: усечь до 32 бит, затем расширить
#[inline]
pub const fn decode_sig(raw: u64) -> i64 {
    (raw as u32) as i32 as i64
}

/// Что адресует `kill(pid, sig)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillTarget {
    /// `pid > 0`: ровно этот процесс/поток.
    Pid(u64),
    /// `pid == 0`: собственная группа процессов вызывающего.
    OwnGroup,
    /// `pid == -1`: каждый сигнализируемый процесс, кроме группы потоков вызывающего.
    All,
    /// `pid < -1`: группа процессов с id `-pid`.
    Group(u64),
}

/// Проверить `sig` и классифицировать `pid` (Linux: сначала валидность сигнала,
pub fn kill_args(pid: i64, sig: i64) -> Result<(KillTarget, u64), Errno> {
    if !kill_sig_valid(sig) {
        return Err(Errno::EINVAL);
    }
    let target = kill_target(pid)?;
    Ok((target, sig as u64))
}

/// Принимает ли `kill(2)` такой номер сигнала? `0` — проба существования и
#[inline]
pub fn kill_sig_valid(sig: i64) -> bool {
    sig >= 0 && sig <= NSIG_MAX
}

/// Классифицировать `pid_t`, уже знаково расширенный до `i64`.
pub fn kill_target(pid: i64) -> Result<KillTarget, Errno> {
    match pid {
        INT_MIN => Err(Errno::ESRCH),
        0 => Ok(KillTarget::OwnGroup),
        -1 => Ok(KillTarget::All),
        p if p > 0 => Ok(KillTarget::Pid(p as u64)),
        p => Ok(KillTarget::Group((-p) as u64)),
    }
}

/// Может ли процесс с effective uid `sender_euid` сигнализировать цель с real uid
#[inline]
pub fn kill_permits(sender_euid: u32, target_uid: u32, target_euid: u32) -> bool {
    sender_euid == 0 || sender_euid == target_uid || sender_euid == target_euid
}

/// Выбрать ЕДИНСТВЕННЫЙ поток, на который ставится групповой сигнал.
/// поток. В pagh pending-набор по-потоковый, поэтому групповой путь обязан
pub fn pick_group_target(members: &[u64], tgid: u64) -> Option<u64> {
    if members.contains(&tgid) {
        return Some(tgid);
    }
    members.iter().copied().min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_truncates_to_32_bits_then_sign_extends() {
        assert_eq!(decode_pid(0x1_0000_0005), 5);
        // -5 как `int` живёт в младших 32 битах; старшая половина игнорируется.
        assert_eq!(decode_pid(0xFFFF_FFFF_FFFF_FFFB), -5);
        assert_eq!(decode_pid(0xFFFF_FFFB), -5);
        assert_eq!(decode_pid(0xFFFF_FFFF_8000_0000), INT_MIN);
    }

    #[test]
    fn sig_decoding_rejects_negative_ints() {
        assert_eq!(decode_sig(0xFFFF_FFFF), -1);
        assert!(!kill_sig_valid(decode_sig(0xFFFF_FFFF)));
        assert!(kill_sig_valid(0));
        assert!(kill_sig_valid(64));
        assert!(!kill_sig_valid(65));
    }

    #[test]
    fn target_classification_matches_linux() {
        assert_eq!(kill_target(7), Ok(KillTarget::Pid(7)));
        assert_eq!(kill_target(0), Ok(KillTarget::OwnGroup));
        assert_eq!(kill_target(-1), Ok(KillTarget::All));
        assert_eq!(kill_target(-7), Ok(KillTarget::Group(7)));
        assert_eq!(kill_target(INT_MIN), Err(Errno::ESRCH));
    }

    #[test]
    fn invalid_sig_wins_over_target_lookup() {
        // Linux проверяет сигнал до разрешения pid, поэтому плохой pid вместе с
        assert_eq!(kill_args(0xDEAD, 65), Err(Errno::EINVAL));
        assert_eq!(kill_args(0xDEAD, 0), Ok((KillTarget::Pid(0xDEAD), 0)));
    }

    #[test]
    fn group_target_prefers_leader_then_lowest() {
        assert_eq!(pick_group_target(&[3, 5, 9], 5), Some(5));
        assert_eq!(pick_group_target(&[3, 5, 9], 4), Some(3));
        assert_eq!(pick_group_target(&[], 4), None);
    }

    #[test]
    fn permission_policy_uses_real_and_effective_target_ids() {
        assert!(kill_permits(0, 0, 0));
        assert!(kill_permits(0, 1000, 1001));
        assert!(kill_permits(1000, 1000, 1001));
        assert!(kill_permits(1000, 1001, 1000));
        assert!(!kill_permits(1000, 1001, 1002));
    }
}
