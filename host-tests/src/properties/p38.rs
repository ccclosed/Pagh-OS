// Feature: full-debian-apt-update, Property 5 (Validates R2.4, R6.1, R6.2): the
// `PackageIndex::footprint()` accounting identity is deterministic and monotone,
// and the streaming builder's package count never decreases as stanzas arrive.
//
// `footprint()` is the Resident_Index_Footprint accounting the design pins
// against the 128 MiB ceiling, summed purely from the component buffer lengths.
// We pin:
//   * Determinism — two builds from the same document report an equal footprint
//     (and the empty index has a stable baseline footprint across builds).
//   * Monotonicity — appending stanzas to a document can only grow the footprint
//     and the record count; any non-empty index has a strictly positive
//     footprint.
//   * Incremental non-decrease — feeding stanzas into a `PackageIndexBuilder`
//     leaves `builder.len()` non-decreasing across pushes.

use alloc::vec::Vec;

use crate::apt_index::{parse_packages, PackageIndex, PackageIndexBuilder, StanzaParser};
use super::packages_doc::packages_doc_strategy;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Property 5: footprint determinism, monotonicity, and builder count
    /// non-decrease.
    #[test]
    fn footprint_accounting_and_monotonicity(
        base in packages_doc_strategy(),
        extra in packages_doc_strategy(),
    ) {
        // --- Determinism: same doc -> equal footprint ----------------------
        let smaller = PackageIndex::from_records(parse_packages(base.as_bytes()));
        let smaller2 = PackageIndex::from_records(parse_packages(base.as_bytes()));
        prop_assert_eq!(smaller.footprint(), smaller2.footprint());

        // Empty index baseline is deterministic.
        let empty_a = PackageIndex::from_records(Vec::new());
        let empty_b = PackageIndex::from_records(Vec::new());
        prop_assert_eq!(empty_a.footprint(), empty_b.footprint());

        // --- Monotonicity: appending stanzas only grows ---------------------
        // Concatenate the two documents (blank line keeps stanzas separated).
        let bigger_doc = if base.is_empty() {
            extra.clone()
        } else {
            let mut s = base.clone();
            s.push_str("\n\n");
            s.push_str(&extra);
            s
        };
        let bigger = PackageIndex::from_records(parse_packages(bigger_doc.as_bytes()));

        prop_assert!(bigger.footprint() >= smaller.footprint());
        prop_assert!(bigger.len() >= smaller.len());

        // Any non-empty index has a strictly positive footprint.
        if !smaller.is_empty() {
            prop_assert!(smaller.footprint() > 0);
        }
        if !bigger.is_empty() {
            prop_assert!(bigger.footprint() > 0);
        }

        // --- Incremental builder: len() is non-decreasing -------------------
        let bytes = bigger_doc.as_bytes();
        let mut builder = PackageIndexBuilder::new();
        let mut parser = StanzaParser::new();
        let mut prev = builder.len();
        let chunk = (bytes.len() / 5).max(1);
        let mut pos = 0;
        while pos < bytes.len() {
            let end = (pos + chunk).min(bytes.len());
            parser.push_view(&bytes[pos..end], &mut builder);
            let now = builder.len();
            prop_assert!(now >= prev);
            prev = now;
            pos = end;
        }
        parser.finish_view(&mut builder);
        prop_assert!(builder.len() >= prev);

        // The fully-streamed builder agrees on record count with the
        // whole-buffer build of the same document.
        let streamed = PackageIndex::from_builder(builder);
        prop_assert_eq!(streamed.len(), bigger.len());
    }
}
