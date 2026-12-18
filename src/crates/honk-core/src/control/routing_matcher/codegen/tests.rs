use super::*;
use crate::routing::Router;
use honk_config::routing::{RoutingCondition, RoutingOutbound, RoutingRule};
use honk_config::types::DialMode;
use serde_json::json;

mod gateway;

fn fields(insn: &bpf_insn) -> (u32, u8, u8, i16, i32) {
    (
        insn.code as u32,
        insn.dst_reg(),
        insn.src_reg(),
        insn.off,
        insn.imm,
    )
}

fn jump_target(insns: &[bpf_insn], index: usize) -> usize {
    (index as isize + 1 + insns[index].off as isize) as usize
}

fn rule(condition: serde_json::Value, outbound: &str) -> RoutingRule {
    RoutingRule {
        name: String::new(),
        condition: serde_json::from_value::<RoutingCondition>(condition).unwrap(),
        outbound: RoutingOutbound::Simple(outbound.into()),
        priority: 0,
        must: false,
        mark: None,
    }
}

fn emit(rules: &[RoutingRule]) -> RoutingBytecode {
    let router = Router::new(rules, "direct").unwrap();
    let ids = std::collections::HashMap::from([("direct".to_string(), 0u8), ("proxy".into(), 1)]);
    let plan = RoutingPushPlan::compile(&router, &ids, DialMode::Ip).unwrap();
    let fds = RoutingMapFds {
        destination_v4: 11,
        destination_v6: 12,
        source_v4: 13,
        source_v6: 14,
        mac: 15,
        domain: 16,
    };
    emit_routing_program(&plan, fds).unwrap()
}

fn lookups(bytecode: &RoutingBytecode) -> Vec<usize> {
    bytecode
        .insns
        .iter()
        .enumerate()
        .filter(|(_, insn)| {
            insn.code as u32 == BPF_JMP | BPF_CALL
                && insn.src_reg() == 0
                && insn.imm == MAP_LOOKUP_ELEM
        })
        .map(|(index, _)| index)
        .collect()
}

/// First instruction of the rule with this id (source lines carry id + 1).
fn rule_start(bytecode: &RoutingBytecode, id: u32) -> usize {
    bytecode
        .lines
        .iter()
        .find(|line| line.line == id + 1)
        .map(|line| line.insn_offset as usize)
        .expect("rule source line")
}

#[test]
fn domain_lookup_stays_in_the_prologue_before_ports() {
    let bytecode = emit(&[rule(
        json!({"port": ["443"], "domain_suffix": ["example.com"]}),
        "proxy",
    )]);
    let calls = lookups(&bytecode);
    assert_eq!(calls.len(), 1);
    assert!(
        bytecode.insns[..calls[0]]
            .iter()
            .any(|insn| fields(insn) == (BPF_LDX | BPF_W | BPF_MEM, READY, R7, MARK, 0))
    );
    let start = rule_start(&bytecode, 0);
    assert!(calls[0] < start);
    assert_eq!(
        fields(&bytecode.insns[start]),
        (BPF_LDX | BPF_W | BPF_MEM, R0, R6, INPUT_DST_PORT, 0)
    );
}

// The readiness mask and the unresolved areas are loaded back from the
// decision's mark, zeroed just before and not written in between, never
// set as constants; each area word comes from its own load.
#[test]
fn readiness_mask_and_lazy_areas_start_as_verifier_unknown_zeros() {
    let bytecode = emit(&[rule(json!({"ip": ["203.0.113.0/24"]}), "proxy")]);
    let insns = &bytecode.insns;
    let zeroed = insns
        .iter()
        .position(|insn| fields(insn) == (BPF_ST | BPF_W | BPF_MEM, R7, 0, MARK, 0))
        .unwrap();
    let mask = zeroed + 5;
    assert!(insns[zeroed + 1..mask].iter().all(|insn| {
        insn.code as u32 == BPF_ST | BPF_W | BPF_MEM && insn.dst_reg() == R7 && insn.off != MARK
    }));
    assert_eq!(
        fields(&insns[mask]),
        (BPF_LDX | BPF_W | BPF_MEM, READY, R7, MARK, 0)
    );
    let mut index = mask + 1;
    for area in [-64, -96, -128] {
        for offset in [0, 8, 16, 24] {
            assert_eq!(
                fields(&insns[index]),
                (BPF_LDX | BPF_W | BPF_MEM, R1, R7, MARK, 0)
            );
            assert_eq!(
                fields(&insns[index + 1]),
                (BPF_STX | BPF_DW | BPF_MEM, R10, R1, area + offset, 0)
            );
            index += 2;
        }
    }
    assert_eq!(index, rule_start(&bytecode, 0));
    assert!(!insns.iter().any(|insn| {
        insn.code as u32 == BPF_ALU64 | BPF_MOV | BPF_K && insn.dst_reg() == READY
    }));
}

#[test]
fn lazy_fact_guard_publishes_its_bit_after_copy_and_zero_paths() {
    let fds = RoutingMapFds {
        destination_v4: 11,
        destination_v6: 12,
        source_v4: 13,
        source_v6: 14,
        mac: 15,
        domain: 16,
    };
    for (kind, bit, area) in [
        (FactKind::Destination, 1, -64),
        (FactKind::Source, 2, -96),
        (FactKind::Mac, 4, -128),
    ] {
        let mut asm = Assembler::new();
        let pass = asm.label();
        let fail = asm.label();
        emit_fact_bit_lazy(&mut asm, kind, 255, pass, fail, &fds).unwrap();
        asm.bind(pass);
        asm.mov_imm(R0, 0).unwrap();
        asm.exit().unwrap();
        asm.bind(fail);
        asm.mov_imm(R0, 1).unwrap();
        asm.exit().unwrap();
        let bytecode = asm.finish().unwrap();
        let insns = &bytecode.insns;
        // The guard tests the mask register itself; the resolution follows
        // on the fall-through and publishes the bit before the bit test.
        let resolved = jump_target(insns, 0);
        assert_eq!(
            fields(&insns[0]),
            (
                BPF_JMP | BPF_JSET | BPF_K,
                READY,
                0,
                (resolved - 1) as i16,
                bit
            )
        );
        let calls = lookups(&bytecode);
        assert_eq!(calls.len(), 1);
        let copy = calls[0] + 2;
        let absent = jump_target(insns, calls[0] + 1);
        let publish = absent + 5;
        assert_eq!(jump_target(insns, copy + 8), publish);
        assert_eq!(
            fields(&insns[publish]),
            (BPF_ALU64 | BPF_OR | BPF_K, READY, 0, 0, bit)
        );
        assert_eq!(publish + 1, resolved);
        assert_eq!(
            fields(&insns[resolved]),
            (BPF_LDX | BPF_W | BPF_MEM, R2, R10, area + 28, 0)
        );
        assert_eq!(insns[resolved + 3].code as u32, BPF_JMP | BPF_JA);
        assert_eq!(jump_target(insns, resolved + 2), resolved + 4);
        assert_eq!(jump_target(insns, resolved + 3), resolved + 6);
    }
}

// The verifier explores fall-through first, so it must copy unknown map scalars
// before visiting the absent path's zeros.
#[test]
fn fact_lookup_copies_or_zeros_its_stack_area_before_rejoining() {
    let fds = RoutingMapFds {
        destination_v4: 11,
        destination_v6: 12,
        source_v4: 13,
        source_v6: 14,
        mac: 15,
        domain: 16,
    };
    for (kind, area) in [
        (FactKind::Domain, -32),
        (FactKind::Destination, -64),
        (FactKind::Source, -96),
        (FactKind::Mac, -128),
    ] {
        let mut asm = Assembler::new();
        emit_fact_lookup(&mut asm, kind, &fds).unwrap();
        let bytecode = asm.finish().unwrap();
        let insns = &bytecode.insns;
        let calls = lookups(&bytecode);
        assert_eq!(calls.len(), 1);
        let call = calls[0];
        let mut copy = call + 2;
        if matches!(kind, FactKind::Domain) {
            assert_eq!(
                fields(&insns[copy]),
                (BPF_ST | BPF_W | BPF_MEM, R7, 0, DOMAIN_FINAL, 1)
            );
            copy += 1;
        }
        let absent = copy + 9;
        assert_eq!(
            fields(&insns[call + 1]),
            (
                BPF_JMP | BPF_JEQ | BPF_K,
                R0,
                0,
                (absent - call - 2) as i16,
                0
            )
        );
        for (word, offset) in [0, 8, 16, 24].into_iter().enumerate() {
            assert_eq!(
                fields(&insns[copy + word * 2]),
                (BPF_LDX | BPF_DW | BPF_MEM, R1, R0, offset, 0)
            );
            assert_eq!(
                fields(&insns[copy + word * 2 + 1]),
                (BPF_STX | BPF_DW | BPF_MEM, R10, R1, area + offset, 0)
            );
            assert_eq!(
                fields(&insns[absent + 1 + word]),
                (BPF_STX | BPF_DW | BPF_MEM, R10, R1, area + offset, 0)
            );
        }
        assert_eq!(
            fields(&insns[absent]),
            (BPF_ALU64 | BPF_MOV | BPF_K, R1, 0, 0, 0)
        );
        assert_eq!(fields(&insns[copy + 8]), (BPF_JMP | BPF_JA, 0, 0, 5, 0));
        assert_eq!(insns.len(), absent + 5);
    }
}

#[test]
fn complete_positive_and_negative_ports_precede_ip_facts() {
    let bytecode = emit(&[
        rule(
            json!({
                "ip": ["203.0.113.0/24"], "source_ip": ["198.51.100.0/24"],
                "port": ["80", "443-445"], "source_port": ["1024-2048", "4096"],
                "not": {"port": ["81", "444"], "source_port": ["1500-1600", "2000"]}
            }),
            "proxy",
        ),
        rule(json!({"ip": ["192.0.2.0/24"]}), "direct"),
    ]);
    let insns = &bytecode.insns;
    let fail = rule_start(&bytecode, 1);
    let mut start = rule_start(&bytecode, 0);
    let ports = [
        (INPUT_DST_PORT, &[(80, 80), (443, 445)], false),
        (INPUT_SRC_PORT, &[(1024, 2048), (4096, 4096)], false),
        (INPUT_DST_PORT, &[(81, 81), (444, 444)], true),
        (INPUT_SRC_PORT, &[(1500, 1600), (2000, 2000)], true),
    ];
    for (offset, ranges, negated) in ports {
        assert_eq!(
            fields(&insns[start]),
            (BPF_LDX | BPF_W | BPF_MEM, R0, R6, offset, 0)
        );
        let width: usize = ranges
            .iter()
            .map(|(low, high)| if low == high { 1 } else { 4 })
            .sum();
        let next = start + 2 + width;
        let matched = if negated { fail } else { next };
        let mut range = start + 1;
        for &(low, high) in ranges {
            if low == high {
                assert_eq!(
                    fields(&insns[range]),
                    (
                        BPF_JMP | BPF_JEQ | BPF_K,
                        R0,
                        0,
                        i16::try_from(matched - range - 1).unwrap(),
                        low
                    )
                );
                range += 1;
                continue;
            }
            assert_eq!(
                fields(&insns[range]),
                (BPF_JMP | BPF_JGE | BPF_K, R0, 0, 1, low)
            );
            assert_eq!(fields(&insns[range + 1]), (BPF_JMP | BPF_JA, 0, 0, 2, 0));
            assert_eq!(
                fields(&insns[range + 2]),
                (BPF_JMP | BPF_JGT | BPF_K, R0, 0, 1, high)
            );
            assert_eq!(insns[range + 3].code as u32, BPF_JMP | BPF_JA);
            assert_eq!(jump_target(insns, range + 3), matched);
            range += 4;
        }
        assert_eq!(insns[next - 1].code as u32, BPF_JMP | BPF_JA);
        assert_eq!(
            jump_target(insns, next - 1),
            if negated { next } else { fail }
        );
        start = next;
    }
    let (code, dst, _, _, imm) = fields(&insns[start]);
    assert_eq!((code, dst, imm), (BPF_JMP | BPF_JSET | BPF_K, READY, 1));
    assert!(lookups(&bytecode)[0] > start);
}

#[test]
fn assembler_stops_at_instruction_capacity_without_publishing_fixup() {
    let mut asm = Assembler::new();
    asm.insns
        .resize_with(BPF_INSTRUCTION_CAPACITY - 1, || bpf_insn {
            code: 0,
            _bitfield_1: bpf_insn::new_bitfield_1(0, 0),
            off: 0,
            imm: 0,
        });

    let last = asm
        .emit(BPF_JMP | BPF_EXIT, 0, 0, 0, 0)
        .expect("the last instruction within capacity must be emitted");
    assert_eq!(last, BPF_INSTRUCTION_CAPACITY - 1);
    assert_eq!(asm.insns.len(), BPF_INSTRUCTION_CAPACITY);

    let past_capacity = asm.label();
    assert!(asm.ja(past_capacity).is_err());
    assert_eq!(asm.insns.len(), BPF_INSTRUCTION_CAPACITY);
    assert!(asm.fixups.is_empty());

    let bytecode = asm
        .finish()
        .expect("a boundary-sized program must still finish");
    assert_eq!(bytecode.insns.len(), BPF_INSTRUCTION_CAPACITY);
    assert_eq!(bytecode.insns[last].code, (BPF_JMP | BPF_EXIT) as u8);
}

#[test]
fn assembler_rejects_unresolved_referenced_label() {
    let mut asm = Assembler::new();
    let missing = asm.label();
    asm.ja(missing).expect("jump itself should be emitted");

    assert!(asm.finish().is_err());
}

#[test]
fn assembler_accepts_signed_jump_range_endpoints() {
    let mut forward = Assembler::new();
    let target = forward.label();
    let _unused = forward.label();
    forward.ja(target).unwrap();
    forward
        .insns
        .resize_with(i16::MAX as usize + 1, || bpf_insn {
            code: 0,
            _bitfield_1: bpf_insn::new_bitfield_1(0, 0),
            off: 0,
            imm: 0,
        });
    forward.bind(target);
    let bytecode = forward.finish().unwrap();
    assert_eq!(bytecode.insns[0].off, i16::MAX);

    let mut backward = Assembler::new();
    let target = backward.label();
    backward.bind(target);
    backward.insns.resize_with(i16::MAX as usize, || bpf_insn {
        code: 0,
        _bitfield_1: bpf_insn::new_bitfield_1(0, 0),
        off: 0,
        imm: 0,
    });
    backward.ja(target).unwrap();
    let bytecode = backward.finish().unwrap();
    assert_eq!(bytecode.insns[i16::MAX as usize].off, i16::MIN);

    let mut too_far_forward = Assembler::new();
    let target = too_far_forward.label();
    too_far_forward.ja(target).unwrap();
    too_far_forward
        .insns
        .resize_with(i16::MAX as usize + 2, || bpf_insn {
            code: 0,
            _bitfield_1: bpf_insn::new_bitfield_1(0, 0),
            off: 0,
            imm: 0,
        });
    too_far_forward.bind(target);
    assert!(too_far_forward.finish().is_err());

    let mut too_far_backward = Assembler::new();
    let target = too_far_backward.label();
    too_far_backward.bind(target);
    too_far_backward
        .insns
        .resize_with(i16::MAX as usize + 1, || bpf_insn {
            code: 0,
            _bitfield_1: bpf_insn::new_bitfield_1(0, 0),
            off: 0,
            imm: 0,
        });
    too_far_backward.ja(target).unwrap();
    assert!(too_far_backward.finish().is_err());
}

#[test]
fn tailcall_routing_program_emits_valid_prologue_epilogue_and_zero_subcalls() {
    let fds = RoutingMapFds {
        destination_v4: 11,
        destination_v6: 12,
        source_v4: 13,
        source_v6: 14,
        mac: 15,
        domain: 16,
    };
    let tc = TailCallRoutingFds {
        pkt_scratch_map: 21,
        stage_prog_array: 22,
        input_offset: 160,
        output_offset: 288,
        status_offset: 632,
        cont_offset: 636,
    };
    let ids = std::collections::HashMap::from([("direct".to_string(), 0u8), ("proxy".into(), 2)]);
    let empty_router = Router::new(&[], "direct").unwrap();
    let empty_plan = RoutingPushPlan::compile(&empty_router, &ids, DialMode::Ip).unwrap();
    let cond_router = Router::new(
        &[rule(
            json!({"port": ["443"], "domain_suffix": ["example.com"]}),
            "proxy",
        )],
        "direct",
    )
    .unwrap();
    let cond_plan = RoutingPushPlan::compile(&cond_router, &ids, DialMode::Ip).unwrap();
    let mut unconditional_plan = empty_plan.clone();
    unconditional_plan.rules.push(super::super::KernelRule {
        id: 0,
        source: "always -> direct".to_string(),
        conditions: vec![],
        action: KernelAction {
            outbound: 0,
            mark: None,
            must: true,
            direct_mark_index: None,
        },
    });

    for plan in [&empty_plan, &cond_plan, &unconditional_plan] {
        let bytecode = emit_tailcall_routing_program(plan, fds, tc).unwrap();
        let mut saw_lookup = false;
        let mut saw_tail_call = false;
        let mut min_fp_off = 0i16;
        for insn in &bytecode.insns {
            if insn.code == (BPF_JMP | BPF_CALL) as u8 {
                assert_ne!(
                    insn.src_reg(),
                    1,
                    "tail-call routing program must never emit BPF_PSEUDO_CALL"
                );
                if insn.imm == MAP_LOOKUP_ELEM {
                    saw_lookup = true;
                }
                if insn.imm == TAIL_CALL_HELPER {
                    saw_tail_call = true;
                }
            }
            if (insn.dst_reg() == R10 || insn.src_reg() == R10) && insn.off < min_fp_off {
                min_fp_off = insn.off;
            }
        }
        assert!(saw_lookup, "prologue must look up PKT_SCRATCH_KEY[0]");
        assert!(saw_tail_call, "epilogue must tail-call COMPAT_STAGE_PROGS");
        assert!(
            -min_fp_off <= 512,
            "stack depth {} exceeds 512 bytes",
            -min_fp_off
        );
    }
}

#[test]
fn tailcall_routing_caps_pname_unroll_to_task_comm_len() {
    let fds = RoutingMapFds {
        destination_v4: 11,
        destination_v6: 12,
        source_v4: 13,
        source_v6: 14,
        mac: 15,
        domain: 16,
    };
    let tc = TailCallRoutingFds {
        pkt_scratch_map: 21,
        stage_prog_array: 22,
        input_offset: 96,
        output_offset: 224,
        status_offset: 568,
        cont_offset: 572,
    };
    let rules = vec![
        rule(
            json!({"process_name": ["dnsmasq", "clash", "curl", "com.example.very.long.android.app"]}),
            "direct",
        ),
        rule(
            json!({"process_name": ["sshd", "nginx", "systemd", "adb"]}),
            "proxy",
        ),
    ];
    let router = Router::new(&rules, "direct").unwrap();
    let ids = std::collections::HashMap::from([("direct".to_string(), 0u8), ("proxy".into(), 1)]);
    let plan = RoutingPushPlan::compile(&router, &ids, DialMode::Ip).unwrap();

    let full = emit_routing_program(&plan, fds).unwrap();
    let compat = emit_tailcall_routing_program(&plan, fds, tc).unwrap();

    assert!(
        compat.insns.len() * 3 < full.insns.len(),
        "compat-5x comm-bounded pname codegen ({}) should be far smaller than 64-byte argv0 ({})",
        compat.insns.len(),
        full.insns.len()
    );
}

#[test]
fn tailcall_routing_chunks_match_single_program_bit_for_bit() {
    use std::collections::HashMap;

    const PKT_MAP_FD: i32 = 21;
    const STAGE_PROG_FD: i32 = 22;
    const CHAIN_PROG_FD: i32 = 31;
    const CHAIN_SCRATCH_FD: i32 = 32;
    const DST_V4_FD: i32 = 11;
    const DST_V6_FD: i32 = 12;
    const SRC_V4_FD: i32 = 13;
    const SRC_V6_FD: i32 = 14;
    const MAC_FD: i32 = 15;
    const DOMAIN_FD: i32 = 16;

    const PKT_SIZE: usize = 576;
    const INPUT_OFF: i16 = 96;
    const OUTPUT_OFF: i16 = 224;
    const STATUS_OFF: i16 = 568;
    const CONT_OFF: i16 = 572;

    let fds = RoutingMapFds {
        destination_v4: DST_V4_FD,
        destination_v6: DST_V6_FD,
        source_v4: SRC_V4_FD,
        source_v6: SRC_V6_FD,
        mac: MAC_FD,
        domain: DOMAIN_FD,
    };
    let tc = TailCallRoutingFds {
        pkt_scratch_map: PKT_MAP_FD,
        stage_prog_array: STAGE_PROG_FD,
        input_offset: INPUT_OFF,
        output_offset: OUTPUT_OFF,
        status_offset: STATUS_OFF,
        cont_offset: CONT_OFF,
    };
    let chain = TailCallChainFds {
        chain_prog_array: CHAIN_PROG_FD,
        chain_scratch_map: CHAIN_SCRATCH_FD,
    };

    // Build a multi-category policy with enough rules to span 4+ chunks under
    // the emergency order-0 (960-insn) budget.
    let mut rules = Vec::new();
    for i in 0..8u8 {
        rules.push(rule(
            json!({"process_name": [format!("app{i}"), format!("svc{i}x"), "very.long.over.sixteen.name"]}),
            "proxy",
        ));
    }
    rules.push(rule(
        json!({"domain_suffix": ["example.com"], "port": ["443"]}),
        "proxy",
    ));
    for i in 1..=10u8 {
        rules.push(rule(
            json!({"ip": [format!("198.51.{i}.0/24")], "port": ["80", "443"]}),
            if i % 2 == 0 { "direct" } else { "proxy" },
        ));
    }
    rules.push(rule(
        json!({"source_ip": ["10.99.0.0/16"], "process_name": ["dnsmasq"]}),
        "direct",
    ));
    rules.push(rule(json!({"ip": ["203.0.113.0/24"]}), "proxy"));

    let router = Router::new(&rules, "direct").unwrap();
    let ids = HashMap::from([("direct".to_string(), 0u8), ("proxy".into(), 2)]);
    let mut plan = RoutingPushPlan::compile(&router, &ids, DialMode::Domain).unwrap();
    plan.enable_trace(true);

    let single = emit_tailcall_routing_program(&plan, fds, tc).unwrap();
    let chunk_plan = plan_tailcall_routing_chunks(&plan, COMPAT_FALLBACK_CHUNK_MAX_INSNS).unwrap();
    assert!(
        chunk_plan.chunk_count() >= 3,
        "expected >= 3 chunks under 960-insn budget, got {}",
        chunk_plan.chunk_count()
    );
    assert!(chunk_plan.chunk_count() <= COMPAT_MAX_ROUTING_CHUNKS);

    let chunks =
        emit_tailcall_routing_chunks(&plan, fds, tc, Some(chain), &chunk_plan).unwrap();
    assert_eq!(chunks.len(), chunk_plan.chunk_count());

    // Structural verifier invariants on every chunk.
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(
            chunk.insns.len() <= COMPAT_FALLBACK_CHUNK_MAX_INSNS,
            "chunk {idx} had {} insns > {}",
            chunk.insns.len(),
            COMPAT_FALLBACK_CHUNK_MAX_INSNS
        );
        let mut min_fp_off = 0i16;
        for (pc, insn) in chunk.insns.iter().enumerate() {
            if insn.code == (BPF_JMP | BPF_CALL) as u8 {
                assert_ne!(insn.src_reg(), 1, "chunk {idx} must not emit BPF_PSEUDO_CALL");
            }
            let cls = insn.code as u32 & 0x07;
            if matches!(cls, BPF_JMP | BPF_JMP32)
                && !matches!(insn.code as u32 & 0xf0, BPF_CALL | BPF_EXIT)
            {
                let target = pc as isize + 1 + insn.off as isize;
                assert!(
                    target >= 0 && (target as usize) < chunk.insns.len(),
                    "chunk {idx} pc {pc} jump target {target} out of bounds (len={})",
                    chunk.insns.len()
                );
            }
            if (insn.dst_reg() == R10 || insn.src_reg() == R10) && insn.off < min_fp_off {
                min_fp_off = insn.off;
            }
        }
        assert!(
            -min_fp_off <= 512,
            "chunk {idx} stack depth {} > 512",
            -min_fp_off
        );
    }

    // Minimal faithful eBPF VM for tail-call routing verification.
    #[derive(Clone)]
    enum Ptr {
        Scalar(u64),
        Ctx,
        Stack(i32),
        Pkt(i32),
        Chain(i32),
        MapFd(i32),
        FactVal(Vec<u8>, i32),
    }

    struct VmMaps {
        dst_v4: HashMap<[u8; 4], [u8; 32]>,
        src_v4: HashMap<[u8; 4], [u8; 32]>,
        domain: HashMap<[u8; 16], [u8; 32]>,
        dst_v4_lookups: usize,
        src_v4_lookups: usize,
        domain_lookups: usize,
    }

    fn read_bytes<'a>(
        ptr: &'a Ptr,
        off: i16,
        len: usize,
        stack: &'a [u8; 512],
        pkt: &'a [u8; PKT_SIZE],
        chain: &'a [u8; COMPAT_CHAIN_SCRATCH_SIZE as usize],
    ) -> &'a [u8] {
        match ptr {
            Ptr::Stack(base) => {
                let pos = (512 + *base + i32::from(off)) as usize;
                &stack[pos..pos + len]
            }
            Ptr::Pkt(base) => {
                let pos = (*base + i32::from(off)) as usize;
                &pkt[pos..pos + len]
            }
            Ptr::Chain(base) => {
                let pos = (*base + i32::from(off)) as usize;
                &chain[pos..pos + len]
            }
            Ptr::FactVal(buf, base) => {
                let pos = (*base + i32::from(off)) as usize;
                &buf[pos..pos + len]
            }
            _ => panic!("invalid memory read base"),
        }
    }

    fn write_bytes(
        ptr: &Ptr,
        off: i16,
        data: &[u8],
        stack: &mut [u8; 512],
        pkt: &mut [u8; PKT_SIZE],
        chain: &mut [u8; COMPAT_CHAIN_SCRATCH_SIZE as usize],
    ) {
        match ptr {
            Ptr::Stack(base) => {
                let pos = (512 + *base + i32::from(off)) as usize;
                stack[pos..pos + data.len()].copy_from_slice(data);
            }
            Ptr::Pkt(base) => {
                let pos = (*base + i32::from(off)) as usize;
                pkt[pos..pos + data.len()].copy_from_slice(data);
            }
            Ptr::Chain(base) => {
                let pos = (*base + i32::from(off)) as usize;
                chain[pos..pos + data.len()].copy_from_slice(data);
            }
            _ => panic!("invalid memory write base"),
        }
    }

    fn run_chain(
        progs: &[RoutingBytecode],
        pkt_init: &[u8; PKT_SIZE],
        maps: &mut VmMaps,
    ) -> ([u8; PKT_SIZE], u32, usize) {
        let mut pkt = *pkt_init;
        let mut chain_buf = [0xAAu8; COMPAT_CHAIN_SCRATCH_SIZE as usize];
        let mut prog_idx = 0usize;
        let mut tail_hops = 0usize;

        loop {
            let insns = &progs[prog_idx].insns;
            let mut stack = [0xCCu8; 512];
            let mut regs = [
                Ptr::Scalar(0),
                Ptr::Ctx,
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Scalar(0),
                Ptr::Stack(0),
            ];
            let mut spilled: HashMap<i32, Ptr> = HashMap::new();
            let mut pc = 0usize;

            while pc < insns.len() {
                let insn = &insns[pc];
                let code = insn.code as u32;
                let dst = insn.dst_reg() as usize;
                let src = insn.src_reg() as usize;
                let off = insn.off;
                let imm = insn.imm;

                match code {
                    c if c == (BPF_LD | BPF_DW | BPF_IMM) => {
                        assert_eq!(src as u8, PSEUDO_MAP_FD);
                        regs[dst] = Ptr::MapFd(imm);
                        pc += 2;
                        continue;
                    }
                    c if c == (BPF_ALU64 | BPF_MOV | BPF_X) => {
                        regs[dst] = regs[src].clone();
                    }
                    c if c == (BPF_ALU64 | BPF_MOV | BPF_K) => {
                        regs[dst] = Ptr::Scalar(imm as i64 as u64);
                    }
                    c if c == (BPF_ALU64 | BPF_K) => {
                        regs[dst] = match &regs[dst] {
                            Ptr::Stack(b) => Ptr::Stack(b + imm),
                            Ptr::Pkt(b) => Ptr::Pkt(b + imm),
                            Ptr::Chain(b) => Ptr::Chain(b + imm),
                            Ptr::Scalar(v) => Ptr::Scalar(v.wrapping_add(imm as i64 as u64)),
                            _ => panic!("unsupported add_imm target"),
                        };
                    }
                    c if c == (BPF_ALU64 | BPF_AND | BPF_K) => {
                        let Ptr::Scalar(v) = regs[dst] else { panic!("and on non-scalar") };
                        regs[dst] = Ptr::Scalar(v & (imm as i64 as u64));
                    }
                    c if c == (BPF_ALU64 | BPF_OR | BPF_K) => {
                        let Ptr::Scalar(v) = regs[dst] else { panic!("or on non-scalar") };
                        regs[dst] = Ptr::Scalar(v | (imm as i64 as u64));
                    }
                    c if c == (BPF_LDX | BPF_B | BPF_MEM) => {
                        let b = read_bytes(&regs[src], off, 1, &stack, &pkt, &chain_buf);
                        regs[dst] = Ptr::Scalar(b[0] as u64);
                    }
                    c if c == (BPF_LDX | BPF_H | BPF_MEM) => {
                        let b = read_bytes(&regs[src], off, 2, &stack, &pkt, &chain_buf);
                        regs[dst] = Ptr::Scalar(u16::from_ne_bytes(b.try_into().unwrap()) as u64);
                    }
                    c if c == (BPF_LDX | BPF_W | BPF_MEM) => {
                        let b = read_bytes(&regs[src], off, 4, &stack, &pkt, &chain_buf);
                        regs[dst] = Ptr::Scalar(u32::from_ne_bytes(b.try_into().unwrap()) as u64);
                    }
                    c if c == (BPF_LDX | BPF_DW | BPF_MEM) => {
                        if let Ptr::Stack(base) = regs[src] {
                            let slot = base + i32::from(off);
                            if let Some(p) = spilled.get(&slot) {
                                regs[dst] = p.clone();
                                pc += 1;
                                continue;
                            }
                        }
                        let b = read_bytes(&regs[src], off, 8, &stack, &pkt, &chain_buf);
                        regs[dst] = Ptr::Scalar(u64::from_ne_bytes(b.try_into().unwrap()));
                    }
                    c if c == (BPF_STX | BPF_W | BPF_MEM) => {
                        let Ptr::Scalar(v) = regs[src] else { panic!("stx_w non-scalar") };
                        write_bytes(
                            &regs[dst],
                            off,
                            &(v as u32).to_ne_bytes(),
                            &mut stack,
                            &mut pkt,
                            &mut chain_buf,
                        );
                    }
                    c if c == (BPF_STX | BPF_DW | BPF_MEM) => {
                        match (&regs[dst], &regs[src]) {
                            (Ptr::Stack(base), Ptr::Scalar(v)) => {
                                let slot = base + i32::from(off);
                                spilled.remove(&slot);
                                write_bytes(
                                    &regs[dst],
                                    off,
                                    &v.to_ne_bytes(),
                                    &mut stack,
                                    &mut pkt,
                                    &mut chain_buf,
                                );
                            }
                            (Ptr::Stack(base), ptr) => {
                                spilled.insert(base + i32::from(off), ptr.clone());
                            }
                            (_, Ptr::Scalar(v)) => {
                                write_bytes(
                                    &regs[dst],
                                    off,
                                    &v.to_ne_bytes(),
                                    &mut stack,
                                    &mut pkt,
                                    &mut chain_buf,
                                );
                            }
                            _ => panic!("stx_dw pointer to non-stack"),
                        }
                    }
                    c if c == (BPF_ST | BPF_W | BPF_MEM) => {
                        write_bytes(
                            &regs[dst],
                            off,
                            &(imm as u32).to_ne_bytes(),
                            &mut stack,
                            &mut pkt,
                            &mut chain_buf,
                        );
                    }
                    c if c == (BPF_JMP | BPF_JA) => {
                        pc = (pc as isize + 1 + off as isize) as usize;
                        continue;
                    }
                    c if (c & 0x07) == BPF_JMP && (c & 0x08) == BPF_K && !matches!(c & 0xf0, BPF_CALL | BPF_EXIT) => {
                        let val = match &regs[dst] {
                            Ptr::Scalar(v) => *v,
                            Ptr::Pkt(_) | Ptr::Chain(_) | Ptr::FactVal(_, _) => 1,
                            _ => panic!("jmp on unexpected reg"),
                        };
                        let k = imm as i64 as u64;
                        let taken = match c & 0xf0 {
                            BPF_JEQ => val == k,
                            BPF_JNE => val != k,
                            BPF_JGT => val > k,
                            BPF_JGE => val >= k,
                            BPF_JLT => val < k,
                            BPF_JSET => (val & k) != 0,
                            op => panic!("unsupported jmp op {op:#x}"),
                        };
                        if taken {
                            pc = (pc as isize + 1 + off as isize) as usize;
                            continue;
                        }
                    }
                    c if (c & 0x07) == BPF_JMP32 && (c & 0x08) == BPF_K => {
                        let Ptr::Scalar(v) = regs[dst] else { panic!("jmp32 non-scalar") };
                        let lhs = v as u32;
                        let rhs = imm as u32;
                        let taken = match c & 0xf0 {
                            BPF_JNE => lhs != rhs,
                            BPF_JEQ => lhs == rhs,
                            op => panic!("unsupported jmp32 op {op:#x}"),
                        };
                        if taken {
                            pc = (pc as isize + 1 + off as isize) as usize;
                            continue;
                        }
                    }
                    c if c == (BPF_JMP | BPF_CALL) => match imm {
                        MAP_LOOKUP_ELEM => {
                            let Ptr::MapFd(fd) = regs[1] else { panic!("map_lookup non-map") };
                            regs[0] = match fd {
                                PKT_MAP_FD => Ptr::Pkt(0),
                                CHAIN_SCRATCH_FD => Ptr::Chain(0),
                                DOMAIN_FD => {
                                    maps.domain_lookups += 1;
                                    let k: [u8; 16] = read_bytes(&regs[2], 0, 16, &stack, &pkt, &chain_buf)
                                        .try_into()
                                        .unwrap();
                                    maps.domain
                                        .get(&k)
                                        .map_or(Ptr::Scalar(0), |v| Ptr::FactVal(v.to_vec(), 0))
                                }
                                DST_V4_FD => {
                                    maps.dst_v4_lookups += 1;
                                    let k: [u8; 4] = read_bytes(&regs[2], 4, 4, &stack, &pkt, &chain_buf)
                                        .try_into()
                                        .unwrap();
                                    maps.dst_v4
                                        .get(&k)
                                        .map_or(Ptr::Scalar(0), |v| Ptr::FactVal(v.to_vec(), 0))
                                }
                                SRC_V4_FD => {
                                    maps.src_v4_lookups += 1;
                                    let k: [u8; 4] = read_bytes(&regs[2], 4, 4, &stack, &pkt, &chain_buf)
                                        .try_into()
                                        .unwrap();
                                    maps.src_v4
                                        .get(&k)
                                        .map_or(Ptr::Scalar(0), |v| Ptr::FactVal(v.to_vec(), 0))
                                }
                                DST_V6_FD | SRC_V6_FD | MAC_FD => Ptr::Scalar(0),
                                other => panic!("unexpected map fd {other}"),
                            };
                        }
                        TAIL_CALL_HELPER => {
                            let Ptr::Ctx = regs[1] else { panic!("tail_call R1 != ctx") };
                            let Ptr::MapFd(fd) = regs[2] else { panic!("tail_call R2 != map") };
                            let Ptr::Scalar(idx) = regs[3] else { panic!("tail_call R3 != scalar") };
                            tail_hops += 1;
                            if fd == CHAIN_PROG_FD {
                                prog_idx = idx as usize;
                                assert!(prog_idx < progs.len());
                                break;
                            }
                            assert_eq!(fd, STAGE_PROG_FD);
                            return (pkt, idx as u32, tail_hops);
                        }
                        other => panic!("unexpected helper {other}"),
                    },
                    c if c == (BPF_JMP | BPF_EXIT) => panic!("unexpected exit without tail_call"),
                    other => panic!("unsupported opcode {other:#x} at pc {pc}"),
                }
                pc += 1;
            }
        }
    }

    // Build lookup bitmaps matching `plan.facts`.
    let mut base_dst_v4 = HashMap::new();
    for (key, bitmap) in &plan.facts.destination_v4 {
        let ip = key.data[0].to_ne_bytes();
        let mut bytes = [0u8; 32];
        for (i, w) in bitmap.bitmap.iter().enumerate() {
            bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_ne_bytes());
        }
        base_dst_v4.insert(ip, bytes);
    }
    let mut base_src_v4 = HashMap::new();
    for (key, bitmap) in &plan.facts.source_v4 {
        let ip = key.data[0].to_ne_bytes();
        let mut bytes = [0u8; 32];
        for (i, w) in bitmap.bitmap.iter().enumerate() {
            bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_ne_bytes());
        }
        base_src_v4.insert(ip, bytes);
    }
    let mut base_domain = HashMap::new();
    let mut example_ip = [0u8; 16];
    example_ip[12..16].copy_from_slice(&[93, 184, 216, 34]);
    let mut dom_bits = [0u8; 32];
    dom_bits[0] = 1;
    base_domain.insert(example_ip, dom_bits);

    let make_pkt = |src_ip: [u8; 4], dst_ip: [u8; 4], dst_port: u32, pname: &[u8], trace: bool| {
        let mut pkt = [0u8; PKT_SIZE];
        let inp = INPUT_OFF as usize;
        pkt[inp + INPUT_SRC_IP as usize + 12..inp + INPUT_SRC_IP as usize + 16]
            .copy_from_slice(&src_ip);
        pkt[inp + INPUT_DST_IP as usize + 12..inp + INPUT_DST_IP as usize + 16]
            .copy_from_slice(&dst_ip);
        pkt[inp + INPUT_PNAME as usize..inp + INPUT_PNAME as usize + pname.len()]
            .copy_from_slice(pname);
        pkt[inp + INPUT_PNAME_LEN as usize..inp + INPUT_PNAME_LEN as usize + 4]
            .copy_from_slice(&(pname.len() as u32).to_ne_bytes());
        pkt[inp + INPUT_DST_PORT as usize..inp + INPUT_DST_PORT as usize + 4]
            .copy_from_slice(&dst_port.to_ne_bytes());
        pkt[inp + INPUT_VERSION as usize..inp + INPUT_VERSION as usize + 4]
            .copy_from_slice(&1u32.to_ne_bytes());
        if trace {
            let out = OUTPUT_OFF as usize;
            pkt[out + TRACE_FLAGS as usize..out + TRACE_FLAGS as usize + 4]
                .copy_from_slice(&ROUTE_TRACE_ENABLED.to_ne_bytes());
        }
        pkt[CONT_OFF as usize..CONT_OFF as usize + 4].copy_from_slice(&7u32.to_ne_bytes());
        pkt
    };

    let cases: [(&str, [u8; 4], [u8; 4], u32, &[u8], bool); 6] = [
        ("chunk0_pname", [10, 0, 0, 1], [1, 1, 1, 1], 443, b"app0", true),
        ("mid_domain", [10, 0, 0, 1], [93, 184, 216, 34], 443, b"curl", true),
        ("late_dst_ip", [10, 0, 0, 1], [198, 51, 8, 0], 80, b"other", true),
        ("late_src_and_pname", [10, 99, 0, 0], [1, 1, 1, 1], 53, b"dnsmasq", true),
        ("tail_dst_ip", [10, 0, 0, 1], [203, 0, 113, 0], 8080, b"other", false),
        ("fallback_all_miss", [10, 0, 0, 1], [8, 8, 8, 8], 9999, b"unknown", true),
    ];

    for (name, src_ip, dst_ip, dst_port, pname, trace) in cases {
        let pkt_init = make_pkt(src_ip, dst_ip, dst_port, pname, trace);
        let mut single_maps = VmMaps {
            dst_v4: base_dst_v4.clone(),
            src_v4: base_src_v4.clone(),
            domain: base_domain.clone(),
            dst_v4_lookups: 0,
            src_v4_lookups: 0,
            domain_lookups: 0,
        };
        let mut chunk_maps = VmMaps {
            dst_v4: base_dst_v4.clone(),
            src_v4: base_src_v4.clone(),
            domain: base_domain.clone(),
            dst_v4_lookups: 0,
            src_v4_lookups: 0,
            domain_lookups: 0,
        };

        let (single_pkt, single_cont, _) =
            run_chain(std::slice::from_ref(&single), &pkt_init, &mut single_maps);
        let (chunk_pkt, chunk_cont, _) = run_chain(&chunks, &pkt_init, &mut chunk_maps);

        assert_eq!(
            chunk_cont, single_cont,
            "case {name}: continuation stage mismatch"
        );
        assert_eq!(
            chunk_pkt, single_pkt,
            "case {name}: full ParsedPacket / KernelRouteOutput / trace must match bit-for-bit"
        );
        assert_eq!(
            chunk_maps.domain_lookups, single_maps.domain_lookups,
            "case {name}: domain lookup count mismatch across chunks"
        );
        assert_eq!(
            chunk_maps.dst_v4_lookups, single_maps.dst_v4_lookups,
            "case {name}: dst_v4 lazy cache must carry across chunks without redundant lookups"
        );
        assert_eq!(
            chunk_maps.src_v4_lookups, single_maps.src_v4_lookups,
            "case {name}: src_v4 lazy cache must carry across chunks without redundant lookups"
        );
    }
}
