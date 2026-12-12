//! Trust anchors + построение цепочки сертификатов для серверного TLS-верификатора
//! (серия issue #14) — чистый `core` + `alloc`, panic-free, самодостаточный.
//! Правила fail-closed (issue #14 именно про удаление fail-open путей):
//!     (счёт с 1970), и «я не знаю, который час» должен отказывать в handshake,

use alloc::vec;
use alloc::vec::Vec;

use super::tls_verify::verify_certificate_signature;
use super::x509::{
    find_extension, parse_basic_constraints, parse_certificate, CertificateRef, DerError, SpkiKey,
    OID_EXT_BASIC_CONSTRAINTS,
};

/// Нижняя граница clock gate: 2025-01-01T00:00:00Z в Unix-секундах.
pub const CLOCK_FLOOR: i64 = 1_735_689_600;

/// Почему цепочка отвергнута. Каждый вариант — жёсткий отказ; `PartialEq`, чтобы
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainError {
    /// Ни один trust anchor не совпал с финальным именем эмитента в цепочке.
    NoAnchor,
    /// Цепочка непригодна как есть: сертификат не распарсился или путь между
    IncompleteChain,
    /// Сертификат в пути за своим `notAfter`.
    Expired,
    /// Сертификат в пути до своего `notBefore`.
    NotYetValid,
    /// Системные часы ниже нижней границы — время суток неизвестно, поэтому
    Clock,
    /// Сертификат-эмитент (intermediate или root) не `cA=TRUE`.
    NotCa,
    /// Проверка подписи упала, с нижележащей причиной из
    Verify(super::tls_verify::SigVerifyError),
}

impl From<SigVerifyError> for ChainError {
    fn from(e: SigVerifyError) -> Self {
        ChainError::Verify(e)
    }
}

// Держать alias однозначным в местах использования ниже.
use super::tls_verify::SigVerifyError;

/// Самоподписанный корень, которому доверяет ядро: сырой DER `Name` (сравнивается
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustAnchor<'a> {
    /// Сырой DER subject `Name` anchor'а (та же кодировка, что несут сертификаты,
    pub subject: &'a [u8],
    /// Публичный ключ anchor'а (должен быть поддерживаемым верификатором).
    pub key: SpkiKey<'a>,
}

/// Провалидировать одну серверную цепочку сертификатов против заданных anchor'ов.
pub fn verify_chain(anchors: &[TrustAnchor<'_>], der: &[u8], now: i64) -> Result<(), ChainError> {
    // CLOCK GATE, прежде всего: невыставленный RTC не должен выглядеть как
    if now < CLOCK_FLOOR {
        return Err(ChainError::Clock);
    }

    // Разобрать каждый сертификат, присланный peer'ом. Любая некорректная запись —
    let mut rest = der;
    let mut certs: Vec<CertificateRef<'_>> = Vec::new();
    while !rest.is_empty() {
        let (cert, tail) = parse_certificate(rest).map_err(der_to_chain)?;
        certs.push(cert);
        rest = tail;
    }
    let leaf = match certs.first() {
        Some(c) => *c,
        None => return Err(ChainError::IncompleteChain),
    };

    // Валидность каждого сертификата сообщения проверяется сразу (даже для
    for cert in &certs {
        check_validity(cert, now)?;
    }

    // Идти по пути. `used` отслеживает, какие записи сообщения потреблены как
    let mut used = vec![false; certs.len()];
    used[0] = true;
    let mut current = leaf;
    loop {
        // Есть ли неиспользованный intermediate в сообщении, называющий себя
        let mut name_match_err: Option<ChainError> = None;
        let mut advanced = false;
        for (i, cand) in certs.iter().enumerate() {
            if used[i] || cand.subject != current.issuer {
                continue;
            }
            // Intermediate ОБЯЗАН быть CA (fail closed и на отсутствующем
            let ca = match is_ca(cand) {
                Ok(ca) => ca,
                Err(e) => {
                    if name_match_err.is_none() {
                        name_match_err = Some(e);
                    }
                    continue;
                }
            };
            if !ca {
                if name_match_err.is_none() {
                    name_match_err = Some(ChainError::NotCa);
                }
                continue;
            }
            match verify_certificate_signature(
                current.sig_alg,
                current.tbs,
                current.signature,
                &cand.spki.key,
            ) {
                Ok(()) => {
                    used[i] = true;
                    current = *cand;
                    advanced = true;
                    break;
                }
                Err(e) => {
                    if name_match_err.is_none() {
                        name_match_err = Some(ChainError::Verify(e));
                    }
                }
            }
        }
        if advanced {
            continue;
        }

        // Ни один кандидат не проверился — БЕЗУСЛОВНО перейти к настроенным
        // корня, cross-sign, устаревшая копия), никогда не должен затенять trust
        let mut anchor_err: Option<ChainError> = None;
        for anchor in anchors {
            if anchor.subject != current.issuer {
                continue;
            }
            match verify_certificate_signature(
                current.sig_alg,
                current.tbs,
                current.signature,
                &anchor.key,
            ) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if anchor_err.is_none() {
                        anchor_err = Some(ChainError::Verify(e));
                    }
                }
            }
        }

        // Детерминированный выбор ошибки: побеждает ПЕРВАЯ падающая name-match
        if let Some(e) = name_match_err {
            return Err(e);
        }
        if let Some(e) = anchor_err {
            return Err(e);
        }
        // Ничто не называет эмитента `current`: путь порван (нет intermediate или
        return Err(ChainError::NoAnchor);
    }
}

/// Проверить `not_before <= now <= not_after` для одного сертификата.
fn check_validity(cert: &CertificateRef<'_>, now: i64) -> Result<(), ChainError> {
    if now > cert.validity.not_after {
        return Err(ChainError::Expired);
    }
    if now < cert.validity.not_before {
        return Err(ChainError::NotYetValid);
    }
    Ok(())
}

/// Несёт ли сертификат `basicConstraints cA=TRUE`? Отсутствующее расширение или
fn is_ca(cert: &CertificateRef<'_>) -> Result<bool, ChainError> {
    match find_extension(cert, OID_EXT_BASIC_CONSTRAINTS) {
        Ok(Some(octets)) => parse_basic_constraints(octets).map_err(der_to_chain),
        Ok(None) => Ok(false),
        Err(e) => Err(der_to_chain(e)),
    }
}

/// Отобразить DER-сбой материала цепочки в ошибку цепочки (некорректный ввод
fn der_to_chain(e: DerError) -> ChainError {
    let _ = e;
    ChainError::IncompleteChain
}

// ───────────────────────────── self-tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// `TrustAnchor`, собранный из сырых байтов для проверок диспетчера.
    #[test]
    fn clock_gate_rejects_below_floor() {
        let anchor = TrustAnchor {
            subject: &[0x30, 0x00],
            key: SpkiKey::Unsupported,
        };
        // На секунду раньше нижней границы: «часы реально не выставлены».
        assert_eq!(
            verify_chain(&[anchor], &[], CLOCK_FLOOR - 1),
            Err(ChainError::Clock)
        );
        // На нижней границе и выше гейт пропускает (пустой DER падает позже, но
        assert_eq!(
            verify_chain(&[anchor], &[], CLOCK_FLOOR),
            Err(ChainError::IncompleteChain)
        );
    }
}
