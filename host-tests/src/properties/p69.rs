// Feature: hybrid IPC stage S1 (`src/ipc/abi.rs`), property P69.
//
// Это ABI между ядром и userspace-схемами, но на этапе S1 — только раскладка
// записей и чистый кодек. Ошибка здесь не падает сразу: сдвинутое поле `args`
// или принятый от пользователя `tag`/`caller` всплывёт позже как чужой запрос
// или потерянный аргумент. Поэтому свойство фиксирует ровно контракт спеки §4.2
// и §4.7: размеры/выравнивание, little-endian round trip, доверие только ядру
// (`decode_sqe` обнуляет `tag`/`caller`), `EINVAL` на неизвестное и отсутствие
// паник на произвольных байтах.

use proptest::prelude::*;

use crate::ipc_abi::{
    bind_caller, decode_cqe, decode_dma_req, decode_irq_req, decode_map_req, decode_sqe, encode_cqe,
    encode_dma_req, encode_irq_req, encode_map_req, encode_sqe, validate_cqe, validate_dma_req,
    validate_irq_req, validate_map_req, validate_sqe, CallerCtx, Cqe, DmaReq, IrqReq, MapReq, Sqe,
    CALLER_CTX_SIZE, CQE_OP_REGULAR, CQE_SIZE, DMA_CACHE_UC, DMA_CACHE_WB, DMA_CACHE_WC,
    DMA_REQ_SIZE, EINVAL, IRQ_EDGE, IRQ_LEVEL, IRQ_REQ_SIZE, MAP_FLAGS_KNOWN, MAP_REQ_SIZE,
    PROT_KNOWN, SQE_FLAGS_KNOWN, SQE_OP_CALL, SQE_OP_CLOSE, SQE_OP_DUP, SQE_OP_FEVENT,
    SQE_OP_IRQ_ACK, SQE_OP_MMAP_PREP, SQE_OP_OPENAT, SQE_OP_READ, SQE_OP_SEND_FD, SQE_OP_WRITE,
    SQE_SIZE,
};

fn caller() -> impl Strategy<Value = CallerCtx> {
    (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(pid, uid, gid, pad)| {
        CallerCtx {
            pid,
            uid,
            gid,
            _pad: pad,
        }
    })
}

fn sqe_opcode() -> impl Strategy<Value = u16> {
    prop_oneof![
        Just(SQE_OP_OPENAT),
        Just(SQE_OP_READ),
        Just(SQE_OP_WRITE),
        Just(SQE_OP_CLOSE),
        Just(SQE_OP_DUP),
        Just(SQE_OP_MMAP_PREP),
        Just(SQE_OP_IRQ_ACK),
        Just(SQE_OP_CALL),
        Just(SQE_OP_FEVENT),
        Just(SQE_OP_SEND_FD),
    ]
}

fn known_sqe_flags() -> impl Strategy<Value = u16> {
    0u16..=SQE_FLAGS_KNOWN
}

fn sqe() -> impl Strategy<Value = Sqe> {
    (
        sqe_opcode(),
        known_sqe_flags(),
        any::<u32>(),
        (
            any::<u64>(),
            any::<u64>(),
            any::<u64>(),
            any::<u64>(),
            any::<u64>(),
            any::<u64>(),
        ),
        caller(),
    )
        .prop_map(|(opcode, flags, tag, args, caller)| Sqe {
            opcode,
            flags,
            tag,
            args: [args.0, args.1, args.2, args.3, args.4, args.5],
            caller,
        })
}

fn cqe() -> impl Strategy<Value = Cqe> {
    (
        any::<u32>(),
        prop_oneof![
            Just(1u16),
            Just(2u16),
            Just(3u16),
            Just(4u16),
        ],
        Just(0u16),
        any::<i64>(),
        (any::<u64>(), any::<u64>()),
    )
        .prop_map(|(tag, opcode, flags, result, extra)| Cqe {
            tag,
            opcode,
            flags,
            result,
            extra: [extra.0, extra.1],
        })
}

fn known_prot() -> impl Strategy<Value = u32> {
    0u32..=PROT_KNOWN
}

fn known_map_flags() -> impl Strategy<Value = u32> {
    0u32..=MAP_FLAGS_KNOWN
}

fn map_req() -> impl Strategy<Value = MapReq> {
    (
        any::<u64>(),
        any::<u64>(),
        known_prot(),
        known_map_flags(),
        any::<u64>(),
        any::<u64>(),
    )
        .prop_map(|(offset, len, prot, flags, addr_hint, out_addr)| MapReq {
            offset,
            len,
            prot,
            flags,
            addr_hint,
            out_addr,
        })
}

fn dma_cache() -> impl Strategy<Value = u32> {
    prop_oneof![Just(DMA_CACHE_WB), Just(DMA_CACHE_UC), Just(DMA_CACHE_WC)]
}

fn dma_align() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0u64), (0u32..=20).prop_map(|n| 1u64 << n)]
}

fn dma_req() -> impl Strategy<Value = DmaReq> {
    (
        any::<u64>(),
        dma_align(),
        dma_cache(),
        any::<u64>(),
        any::<u64>(),
    )
        .prop_map(|(len, align, cache, out_virt, out_phys)| DmaReq {
            len,
            align,
            cache,
            out_virt,
            out_phys,
        })
}

fn irq_req() -> impl Strategy<Value = IrqReq> {
    (any::<u32>(), 0u32..=(IRQ_EDGE | IRQ_LEVEL), any::<u64>(), any::<u64>()).prop_map(
        |(irq, flags, out_fd, out_count)| IrqReq {
            irq,
            flags,
            out_fd,
            out_count,
        },
    )
}

#[test]
fn layout_is_pinned() {
    use core::mem::{align_of, size_of};

    assert_eq!(size_of::<CallerCtx>(), CALLER_CTX_SIZE);
    assert_eq!(align_of::<CallerCtx>(), 4);
    assert_eq!(size_of::<Sqe>(), SQE_SIZE);
    assert_eq!(align_of::<Sqe>(), 8);
    assert_eq!(size_of::<Cqe>(), CQE_SIZE);
    assert_eq!(align_of::<Cqe>(), 8);
    assert_eq!(size_of::<MapReq>(), MAP_REQ_SIZE);
    assert_eq!(align_of::<MapReq>(), 8);
    assert_eq!(size_of::<DmaReq>(), DMA_REQ_SIZE);
    assert_eq!(align_of::<DmaReq>(), 8);
    assert_eq!(size_of::<IrqReq>(), IRQ_REQ_SIZE);
    assert_eq!(align_of::<IrqReq>(), 8);
}

proptest! {
    #[test]
    fn sqe_round_trip_restores_all_fields(s in sqe()) {
        let mut bytes = [0u8; SQE_SIZE];
        encode_sqe(&s, &mut bytes).unwrap();
        let mut decoded = decode_sqe(&bytes).unwrap();
        // `tag`/`caller` from the wire are never trusted; the kernel rebinds them.
        bind_caller(&mut decoded, s.tag, s.caller);
        prop_assert_eq!(decoded, s);
    }

    #[test]
    fn decode_sqe_does_not_trust_tag_or_caller(s in sqe()) {
        let mut bytes = [0u8; SQE_SIZE];
        encode_sqe(&s, &mut bytes).unwrap();
        let decoded = decode_sqe(&bytes).unwrap();
        prop_assert_eq!(decoded.tag, 0);
        prop_assert_eq!(decoded.caller, CallerCtx::ZERO);
        prop_assert_eq!(decoded.opcode, s.opcode);
        prop_assert_eq!(decoded.flags, s.flags);
        prop_assert_eq!(decoded.args, s.args);
    }

    #[test]
    fn cqe_round_trip_restores_all_fields(c in cqe()) {
        let mut bytes = [0u8; CQE_SIZE];
        encode_cqe(&c, &mut bytes).unwrap();
        prop_assert_eq!(decode_cqe(&bytes).unwrap(), c);
    }

    #[test]
    fn map_req_round_trip_restores_all_fields(req in map_req()) {
        let mut bytes = [0u8; MAP_REQ_SIZE];
        encode_map_req(&req, &mut bytes).unwrap();
        prop_assert_eq!(decode_map_req(&bytes).unwrap(), req);
    }

    #[test]
    fn dma_req_round_trip_restores_all_fields(req in dma_req()) {
        let mut bytes = [0u8; DMA_REQ_SIZE];
        encode_dma_req(&req, &mut bytes).unwrap();
        prop_assert_eq!(decode_dma_req(&bytes).unwrap(), req);
    }

    #[test]
    fn irq_req_round_trip_restores_all_fields(req in irq_req()) {
        let mut bytes = [0u8; IRQ_REQ_SIZE];
        encode_irq_req(&req, &mut bytes).unwrap();
        prop_assert_eq!(decode_irq_req(&bytes).unwrap(), req);
    }

    #[test]
    fn unknown_sqe_opcode_is_einval(opcode in 0u16..=u16::MAX) {
        prop_assume!(!crate::ipc_abi::sqe_opcode_known(opcode));
        let req = Sqe { opcode, ..Sqe::default() };
        prop_assert_eq!(validate_sqe(&req), Err(EINVAL));
        let mut bytes = [0u8; SQE_SIZE];
        encode_sqe(&req, &mut bytes).unwrap();
        prop_assert_eq!(decode_sqe(&bytes), Err(EINVAL));
    }

    #[test]
    fn unknown_sqe_flags_are_einval(flags in 0u16..=u16::MAX) {
        prop_assume!(flags & !SQE_FLAGS_KNOWN != 0);
        let req = Sqe { opcode: SQE_OP_OPENAT, flags, ..Sqe::default() };
        prop_assert_eq!(validate_sqe(&req), Err(EINVAL));
    }

    #[test]
    fn unknown_cqe_opcode_is_einval(opcode in 0u16..=u16::MAX) {
        prop_assume!(!crate::ipc_abi::cqe_opcode_known(opcode));
        let c = Cqe { opcode, ..Cqe::default() };
        prop_assert_eq!(validate_cqe(&c), Err(EINVAL));
    }

    #[test]
    fn unknown_map_bits_are_einval(prot in any::<u32>(), flags in any::<u32>()) {
        prop_assume!(prot & !PROT_KNOWN != 0 || flags & !MAP_FLAGS_KNOWN != 0);
        let req = MapReq { prot, flags, ..MapReq::default() };
        prop_assert_eq!(validate_map_req(&req), Err(EINVAL));
    }

    #[test]
    fn malformed_dma_align_or_cache_is_einval(
        align in any::<u64>(),
        cache in any::<u32>(),
    ) {
        let bad_align = align != 0 && !align.is_power_of_two();
        let bad_cache = cache > DMA_CACHE_WC;
        prop_assume!(bad_align || bad_cache);
        let req = DmaReq { align, cache, ..DmaReq::default() };
        prop_assert_eq!(validate_dma_req(&req), Err(EINVAL));
    }

    #[test]
    fn unknown_irq_bits_are_einval(flags in any::<u32>()) {
        prop_assume!(flags & !(IRQ_EDGE | IRQ_LEVEL) != 0);
        let req = IrqReq { flags, ..IrqReq::default() };
        prop_assert_eq!(validate_irq_req(&req), Err(EINVAL));
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        let _ = decode_sqe(&bytes);
        let _ = decode_cqe(&bytes);
        let _ = decode_map_req(&bytes);
        let _ = decode_dma_req(&bytes);
        let _ = decode_irq_req(&bytes);
    }

    #[test]
    fn wrong_length_is_einval(len in 0usize..300) {
        prop_assume!(len != SQE_SIZE);
        let bytes = vec![0u8; len];
        prop_assert_eq!(decode_sqe(&bytes), Err(EINVAL));
    }

    #[test]
    fn valid_cqe_opcode_accepts(tag in any::<u32>(), result in any::<i64>()) {
        let c = Cqe { tag, opcode: CQE_OP_REGULAR, flags: 0, result, extra: [1, 2] };
        let mut bytes = [0u8; CQE_SIZE];
        encode_cqe(&c, &mut bytes).unwrap();
        prop_assert_eq!(decode_cqe(&bytes).unwrap(), c);
    }
}
