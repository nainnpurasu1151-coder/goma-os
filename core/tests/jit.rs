//! JIT検証テスト（設計書 §8 段階3 / §9 テストの規律）。
//!
//! 規律： JITの意味論はインタプリタと一致しなければならない。ここでは
//! 同じゲストプログラムをインタプリタと JIT（Native バックエンド＝生成した
//! wasm バイト列そのものを実行）で走らせ、最終 RAM 状態とコア状態ダンプが
//! 一致することを確認する。生成コードが実際に使われたことも統計で確認し、
//! 「成功したふり」をしない。

use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::arm64::Arm64Core;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::machine::Machine;

include!("p2_programs.rs");

const RAM_BASE: u64 = 0x4000_0000;
const RAM_SIZE: usize = 16 * 1024 * 1024;
const RESULT: u64 = RAM_BASE + 0x1000;

fn load_words(machine: &mut Machine, addr: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    machine.bus.ram_mut().load_image(addr, &bytes).unwrap();
}

fn core_with(program: &[u32]) -> (Machine, Arm64Core) {
    let mut machine = Machine::new(RAM_BASE, RAM_SIZE, 64);
    load_words(&mut machine, RAM_BASE, program);
    let mut core = Arm64Core::new();
    core.reset(RAM_BASE).unwrap();
    (machine, core)
}

fn run_to_halt(machine: &mut Machine, core: &mut Arm64Core) -> SliceOutcome {
    for _ in 0..100_000 {
        let (outcome, _) = core.run_slice(&mut machine.bus, 100_000).unwrap();
        if outcome != SliceOutcome::SliceExhausted {
            return outcome;
        }
    }
    panic!("did not halt");
}

fn read64(machine: &mut Machine, addr: u64) -> u64 {
    machine.bus.read(addr, 8).unwrap()
}

/// RAM の作業領域（コード＋結果）を丸ごと読む。
fn ram_dump(machine: &mut Machine) -> Vec<u8> {
    let mut out = Vec::with_capacity(0x4_0000);
    let mut addr = RAM_BASE;
    while addr < RAM_BASE + 0x4_0000 {
        out.extend_from_slice(&machine.bus.read(addr, 8).unwrap().to_le_bytes());
        addr += 8;
    }
    out
}

/// インタプリタ実行と JIT 実行の最終状態が一致することを確認する。
/// 戻り値は JIT 統計（formed, insns_executed）。
fn assert_equiv(program: &[u32]) -> (u64, u64) {
    let (mut m1, mut c1) = core_with(program);
    let o1 = run_to_halt(&mut m1, &mut c1);
    let dump1 = ram_dump(&mut m1);
    let state1 = c1.dump_state();

    let (mut m2, mut c2) = core_with(program);
    c2.jit_enable(JitMode::Native);
    let o2 = run_to_halt(&mut m2, &mut c2);
    let dump2 = ram_dump(&mut m2);
    let state2 = c2.dump_state();

    assert_eq!(o1, o2, "outcome differs");
    assert_eq!(dump1, dump2, "RAM differs between interpreter and JIT");
    assert_eq!(state1, state2, "core state differs between interpreter and JIT");
    let st = c2.jit_stats().unwrap();
    (st.formed, st.insns_executed)
}

// ---------- 既存プログラムでの等価性 ----------

/// 第2段： System命令（MRS／バリア／PSTATE即値）のブロック対象化。
/// ループ先頭が MRS TPIDR_EL1 のブロックが形成され、内部の DMB、
/// DAIFSet/Clr、MRS DAIF、MRS SP_EL0 を含めてインタプリタと一致する。
/// 第1段では先頭の MRS が Stop でブロック自体が形成されなかった。
#[test]
fn jit_system_block_forms_and_matches() {
    let prog: &[u32] = &[
        0xD2848D13, // movz x19, #0x2468
        0xD518D093, // msr tpidr_el1, x19（Stop： インタプリタ実行）
        0xD2800114, // movz x20, #8
        0xD2A80003, // movz x3, #0x4000, lsl #16  (= RAM_BASE)
        0x91400463, // add x3, x3, #0x1000        (= RESULT)
        // loop:
        0xD538D080, // mrs x0, tpidr_el1
        0x8B140000, // add x0, x0, x20
        0xD5033FDF, // dmb ish（バリア）
        0xD50342DF, // msr daifset, #2
        0xD53B4221, // mrs x1, daif
        0xD50342FF, // msr daifclr, #2
        0xD5384102, // mrs x2, sp_el0
        0xF1000694, // subs x20, x20, #1
        0x54FFFF01, // b.ne loop
        0xF9000060, // str x0, [x3]
        0xF9000461, // str x1, [x3, #8]
        0xF9000862, // str x2, [x3, #16]
        0xD2800100, // movz x0, #8
        0xF2B08000, // movk x0, #0x8400, lsl #16（PSCI SYSTEM_OFF）
        0xD4000003, // smc #0
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(formed >= 1 && ran > 0, "System含みブロックが形成されていない: formed={formed} ran={ran}");
    // 結果の絶対値も確認する（等価性だけだと両方間違う場合を拾えない）
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    run_to_halt(&mut m, &mut c);
    assert_eq!(read64(&mut m, RESULT), 0x2469); // tpidr + 最終カウンタ(1)
    assert_eq!(read64(&mut m, RESULT + 8), 0xF << 6); // daifset後の DAIF 読み
    assert_eq!(read64(&mut m, RESULT + 16), 0); // sp_el0
}

/// 第2段： DC ZVA（ページゼロ化ループの先頭になる SYS 命令）の対象化。
/// ループ先頭が DC ZVA のブロックが形成され、64バイト単位のゼロ化と
/// 周辺メモリの不変がインタプリタと一致する。
#[test]
fn jit_dc_zva_block_forms_and_matches() {
    // 作業領域を目印パターンで埋めてから DC ZVA で 256 バイトをゼロ化する。
    let prog: &[u32] = &[
        0xD2A80003, // movz x3, #0x4000, lsl #16
        0x91400463, // add x3, x3, #0x1000        ; x3 = RESULT
        0xAA0303E0, // mov x0, x3                 ; 書き込みポインタ
        0xD2824686, // movz x6, #0x1234
        0xF2A952A6, // movk x6, #0x4952, lsl #16  ; x6 = 0x49521234（目印パターン）
        0xD2800407, // movz x7, #32               ; 32 回 × 8B = 256B
        // fill:
        0xF9000006, // str x6, [x0]
        0x91002000, // add x0, x0, #8
        0xF10004E7, // subs x7, x7, #1
        0x54FFFFA1, // b.ne fill
        0xAA0303E0, // mov x0, x3
        0xD2800087, // movz x7, #4                ; 4 回 × 64B = 256B
        // zva_loop:
        0xD50B7420, // dc zva, x0
        0x91010000, // add x0, x0, #64
        0xF10004E7, // subs x7, x7, #1
        0x54FFFFA1, // b.ne zva_loop
        0xD2800100, // movz x0, #8
        0xF2B08000, // movk x0, #0x8400, lsl #16（PSCI SYSTEM_OFF）
        0xD4000003, // smc #0
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(formed >= 1 && ran > 0, "DC ZVA含みブロックが形成されていない: formed={formed} ran={ran}");
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    run_to_halt(&mut m, &mut c);
    for i in 0..32 {
        assert_eq!(read64(&mut m, RESULT + i * 8), 0, "ZVAでゼロ化されていない: offset {}", i * 8);
    }
}

#[test]
fn jit_equiv_alu_program() {
    let (formed, ran) = assert_equiv(P_ALU);
    assert!(formed >= 1 && ran > 0, "JITが使われていない: formed={formed} ran={ran}");
}

#[test]
fn jit_equiv_ldst_program() {
    // 一回きりの直線プログラムはホット閾値に届かず形成されないのが正しい
    // 挙動（コンパイルが割に合わない）。ここでは等価性のみを確認し、
    // ロード/ストア形の JIT 実行は jit_loop_forms で担保する。
    assert_equiv(P_LDST);
}

#[test]
fn jit_equiv_crc_program() {
    assert_equiv(P_CRC);
}

#[test]
fn jit_equiv_regression_program() {
    assert_equiv(P_REGRESSION);
}

#[test]
fn jit_equiv_exclusive_program() {
    // 排他命令は翻訳対象外。フォールバックしても結果が一致すること。
    assert_equiv(P_EXCL);
}

#[test]
fn jit_equiv_fp_simd_programs() {
    // FP/SIMD は翻訳対象外。フォールバックしても結果が一致すること。
    assert_equiv(P_FP);
    assert_equiv(P_SIMD);
}

// ---------- 専用プログラム ----------

// 簡易エンコーダ（検証済みワードと突き合わせてあるものだけを使う）
fn movz(rd: u32, imm16: u32, hw: u32) -> u32 {
    0xD280_0000 | (hw << 21) | (imm16 << 5) | rd
}
fn add_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0x9100_0000 | (imm12 << 10) | (rn << 5) | rd
}
fn subs_imm(rn: u32, imm12: u32) -> u32 {
    // CMP rn, #imm12
    0xF100_0000 | (imm12 << 10) | (rn << 5) | 31
}
fn b_cond(cond: u32, insn_idx: i32, target_idx: i32) -> u32 {
    let off = (target_idx - insn_idx) as i64;
    0x5400_0000 | (((off as u64) & 0x7_FFFF) << 5) as u32 | cond
}
fn b(insn_idx: i32, target_idx: i32) -> u32 {
    let off = (target_idx - insn_idx) as i64;
    0x1400_0000 | ((off as u64) & 0x3FF_FFFF) as u32
}
fn str64(rt: u32, rn: u32, byte_off: u32) -> u32 {
    0xF900_0000 | ((byte_off / 8) << 10) | (rn << 5) | rt
}
fn movk(rd: u32, imm16: u32, hw: u32) -> u32 {
    0xF280_0000 | (hw << 21) | (imm16 << 5) | rd
}
const HALT_TAIL: [u32; 3] = [0xD280_0100, 0xF2B0_8000, 0xD400_0003];

/// ループ合計： x0 = 1+2+...+100。ループ先頭への後方分岐＝自己ループブロック。
#[test]
fn jit_loop_sum() {
    let prog: &[u32] = &[
        movz(0, 0, 0),          // 0: x0 = 0 (acc)
        movz(1, 1, 0),          // 1: x1 = 1 (i)
        movz(2, 101, 0),        // 2: x2 = 101
        0x8B01_0000,            // 3: loop: add x0, x0, x1
        add_imm(1, 1, 1),       // 4: add x1, x1, #1
        0xEB02_003F,            // 5: cmp x1, x2 (subs xzr, x1, x2)
        b_cond(0xB, 6, 3),      // 6: b.lt loop
        movz(3, 0x4000, 1),     // 7: x3 = RAM_BASE
        str64(0, 3, 0x1000),    // 8: str x0, [x3, #0x1000]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(formed >= 1 && ran >= 300, "自己ループがJITで回っていない: formed={formed} ran={ran}");
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 5050);
}

/// ストアを含むブロックの形成・実行（回帰）。
/// 第1段では生成コードの i32.eq（0x46）を自前パーサが受理せず、ストアを
/// 含むブロックは全て形成に失敗していた（意味論はフォールバックで一致
/// するため等価性テストでは検出できなかった）。形成と実行を統計で担保する。
#[test]
fn jit_store_block_forms_and_runs() {
    let prog: &[u32] = &[
        movz(0, 0, 0),          // 0: x0 = 0 (acc)
        movz(1, 1, 0),          // 1: x1 = 1 (i)
        movz(2, 51, 0),         // 2: x2 = 51
        movz(3, 0x4000, 1),     // 3: x3 = RAM_BASE
        0x8B01_0000,            // 4: loop: add x0, x0, x1
        str64(0, 3, 0x1000),    // 5: str x0, [x3, #0x1000]
        add_imm(1, 1, 1),       // 6: add x1, x1, #1
        0xEB02_003F,            // 7: cmp x1, x2
        b_cond(0xB, 8, 4),      // 8: b.lt loop
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(
        formed >= 1 && ran >= 100,
        "ストアを含むブロックがJITで回っていない: formed={formed} ran={ran}"
    );
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 1275);
}

/// 除算の境界： ゼロ除算は 0、SDIV のオーバーフローは被除数を返す。
/// ループで繰り返してブロックを形成させる。
#[test]
fn jit_div_edges() {
    let prog: &[u32] = &[
        movz(10, 0, 0),         // 0: x10 = 0 (counter)
        movz(0, 100, 0),        // 1: x0 = 100
        movz(1, 0, 0),          // 2: x1 = 0
        movz(4, 0x8000, 3),     // 3: x4 = i64::MIN
        0x9280_0005,            // 4: movn x5, #0 → -1
        0x9AC1_0802,            // 5: loop: udiv x2, x0, x1  → 0
        0x9AC5_0C86,            // 6: sdiv x6, x4, x5 → i64::MIN
        0x9AC1_0C07,            // 7: sdiv x7, x0, x1 → 0
        0x9AC1_0808,            // 8: udiv x8, x0, x1 → 0
        add_imm(10, 10, 1),     // 9: add x10, x10, #1
        subs_imm(10, 8),        // 10: cmp x10, #8
        b_cond(0xB, 11, 5),     // 11: b.lt loop
        movz(3, 0x4000, 1),     // 12: x3 = RAM_BASE
        str64(2, 3, 0x1000),    // 13
        str64(6, 3, 0x1008),    // 14
        str64(7, 3, 0x1010),    // 15
        str64(8, 3, 0x1018),    // 16
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(formed >= 1 && ran > 0);
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    run_to_halt(&mut m, &mut c);
    assert_eq!(read64(&mut m, RESULT), 0);
    assert_eq!(read64(&mut m, RESULT + 8), i64::MIN as u64);
    assert_eq!(read64(&mut m, RESULT + 16), 0);
    assert_eq!(read64(&mut m, RESULT + 24), 0);
}

/// 自己書き換えコード： 実行済みブロック内の命令をストアで書き換えたら、
/// 次の実行は新しい命令でなければならない（インタプリタとの一致）。
/// カウンタ 0..4 は +1（ブロックが形成され JIT で回る）、カウンタ 5 で
/// 命令を +100 へ書き換え、5..7 は +100。合計 5*1 + 3*100 = 305。
/// 無効化が壊れていれば 8 になる。
#[test]
fn jit_self_modifying_code() {
    let add1 = add_imm(0, 0, 1); // add x0, x0, #1
    let add100 = add_imm(0, 0, 100); // add x0, x0, #100
    let prog: &[u32] = &[
        movz(9, (add100 & 0xFFFF) as u32, 0), // 0: movz x9, #lo
        0xF2A0_0000 | (((add100 >> 16) & 0xFFFF) << 5) | 9, // 1: movk x9, #hi, lsl 16
        movz(0, 0, 0),          // 2: x0 = 0
        movz(19, 0, 0),         // 3: x19 = 0
        movz(20, 0x4000, 1),    // 4: x20 = RAM_BASE
        subs_imm(19, 5),        // 5: loop: cmp x19, #5
        b_cond(0, 6, 8),        // 6: b.eq 8（書き換え）
        b(7, 9),                // 7: b 9
        0xB900_0000 | ((36 / 4) << 10) | (20 << 5) | 9, // 8: str w9, [x20, #36]（idx9上書き）
        add1,                   // 9: target: add x0, x0, #1
        add_imm(19, 19, 1),     // 10: add x19, x19, #1
        subs_imm(19, 8),        // 11: cmp x19, #8
        b_cond(0xB, 12, 5),     // 12: b.lt loop
        movz(3, 0x4000, 1),     // 13: x3 = RAM_BASE
        str64(0, 3, 0x1000),    // 14: str x0, [x3, #0x1000]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let (formed, ran) = assert_equiv(prog);
    assert!(formed >= 1 && ran > 0, "書き換え前にブロックが形成されていない");
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 305, "自己書き換えが反映されていない");
}

/// ループ内フォーム網羅： LDP（ポストインデックス）、レジスタオフセット LDR、
/// UDIV をループで回し、JIT 実行で結果が一致すること。
#[test]
fn jit_loop_forms() {
    fn add_imm_sh(rd: u32, rn: u32, imm12: u32) -> u32 {
        0x9140_0000 | (imm12 << 10) | (rn << 5) | rd
    }
    let prog: &[u32] = &[
        movz(0, 0, 0),              // 0: x0 = 0 (sum)
        movz(1, 0, 0),              // 1: x1 = 0 (i)
        movz(7, 7, 0),              // 2: x7 = 7
        movz(20, 0x4000, 1),        // 3: x20 = RAM_BASE
        add_imm_sh(20, 20, 2),      // 4: x20 += 0x2000 (data)
        0xAA14_03F5,                // 5: mov x21, x20
        0xA8C1_16A4,                // 6: loop: ldp x4, x5, [x21], #16
        0x8B04_0000,                // 7: add x0, x0, x4
        0x8B05_0000,                // 8: add x0, x0, x5
        0x8B01_0FE2,                // 9: add x2, xzr, x1, lsl #3
        0xF862_6283,                // 10: ldr x3, [x20, x2]
        0x8B03_0000,                // 11: add x0, x0, x3
        0x9AC7_0806,                // 12: udiv x6, x0, x7
        0x8B06_0000,                // 13: add x0, x0, x6
        add_imm(1, 1, 1),           // 14: add x1, x1, #1
        subs_imm(1, 8),             // 15: cmp x1, #8
        b_cond(0xB, 16, 6),         // 16: b.lt loop
        movz(3, 0x4000, 1),         // 17: x3 = RAM_BASE
        str64(0, 3, 0x1000),        // 18: str x0, [x3, #0x1000]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let data: Vec<u64> = (0..16u64).map(|i| i * 3 + 1).collect();
    let run = |jit: bool| -> (u64, u64, u64) {
        let (mut m, mut c) = core_with(prog);
        for (i, v) in data.iter().enumerate() {
            m.bus.write(RAM_BASE + 0x2000 + (i as u64) * 8, 8, *v).unwrap();
        }
        if jit {
            c.jit_enable(JitMode::Native);
        }
        assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
        let st = if jit {
            let s = c.jit_stats().unwrap();
            (s.formed, s.insns_executed)
        } else {
            (0, 0)
        };
        (read64(&mut m, RESULT), st.0, st.1)
    };
    let (want, _, _) = run(false);
    let (got, formed, ran) = run(true);
    assert_eq!(got, want);
    assert!(formed >= 1 && ran > 0, "JITが使われていない: formed={formed} ran={ran}");
    // 期待値を独立に計算する
    let mut sum: u64 = 0;
    for i in 0..8usize {
        sum = sum.wrapping_add(data[2 * i]).wrapping_add(data[2 * i + 1]).wrapping_add(data[i]);
        sum = sum.wrapping_add(sum / 7);
    }
    assert_eq!(got, sum);
}

// ---------- ランダム等価性（データ処理命令の網羅） ----------

/// 決定的 PRNG（xorshift64）。
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }
    fn reg(&mut self) -> u32 {
        self.below(16) // x0..x15 を作業レジスタにする
    }
}

/// 32ビット形・拡張形・論理即値を含むランダム命令。
/// （カーネルのホットパスは32ビット演算を多用するため、64ビット形だけの
/// 検証では不十分）
fn rand_dp32(rng: &mut Rng) -> u32 {
    let (rd, rn, rm) = (rng.reg(), rng.reg(), rng.reg());
    let sht = rng.below(3);
    let amt = rng.below(32);
    let cond = rng.below(16);
    let base = |b: u32| b | (rm << 16) | (rn << 5) | rd;
    match rng.below(14) {
        0 => base(0x0B00_0000) | (sht << 22) | (amt << 10), // add w (shifted)
        1 => base(0x4B00_0000) | (sht << 22) | (amt << 10), // subs w
        2 => base(0x0A00_0000) | (rng.below(4) << 22) | (amt << 10), // and w
        3 => base(0x2A00_0000) | (rng.below(4) << 22) | (amt << 10), // orr w
        4 => base(0x6A00_0000),                             // adcs w
        5 => base(0x1A00_0000),                             // adc w
        6 => base(0x1B00_0000) | (31 << 10),                // mul w
        7 => base(0x1AC0_0800),                            // udiv w
        8 => base(0x1AC0_0C00),                            // sdiv w
        9 => base(0x1A80_0000) | (cond << 12),              // csel w
        10 => {
            // ubfm/sbfm w（immr/imms < 32）
            let b = if rng.below(2) == 0 { 0x5300_0000 } else { 0x1300_0000 };
            b | (rng.below(32) << 16) | (rng.below(32) << 10) | (rn << 5) | rd
        }
        11 => {
            // dataproc1 w: rbit/rev16/rev/clz/cls
            let b = [0x5AC0_0000, 0x5AC0_0400, 0x5AC0_0800, 0x5AC0_1000, 0x5AC0_1400]
                [rng.below(5) as usize];
            b | (rn << 5) | rd
        }
        12 => {
            // add/sub extended（64ビット形、option/imm3 ランダム）
            let b = [0x8B20_0000, 0xAB20_0000, 0xCB20_0000, 0xEB20_0000][rng.below(4) as usize];
            b | (rm << 16) | (rng.below(8) << 13) | (rng.below(5) << 10) | (rn << 5) | rd
        }
        _ => {
            // 論理即値（decode_bitmask の検証済みベクトルから選ぶ）
            let (n, immr, imms) = [
                (1u32, 0u32, 1u32),
                (1, 0, 26),
                (1, 0, 42),
                (0, 8, 39),
                (0, 0, 60),
                (0, 4, 32),
                (1, 1, 0),
                (1, 0, 62),
            ][rng.below(8) as usize];
            let b = [0x9200_0000, 0xB200_0000, 0xD200_0000, 0xF200_0000][rng.below(4) as usize];
            b | (n << 22) | (immr << 16) | (imms << 10) | (rn << 5) | rd
        }
    }
}

/// ランダムなデータ処理命令ワードを1つ作る（翻訳対象の形だけを出す）。
fn rand_dp(rng: &mut Rng) -> u32 {
    let (rd, rn, rm) = (rng.reg(), rng.reg(), rng.reg());
    let sht = rng.below(4);
    let sht_arith = rng.below(3); // 加減算シフト形は ROR 不可（予約＝未定義）
    let amt = rng.below(64);
    let cond = rng.below(16);
    let base = |b: u32| b | (rm << 16) | (rn << 5) | rd;
    match rng.below(24) {
        0 => base(0x8B00_0000) | (sht_arith << 22) | (amt << 10), // add (shifted)
        1 => base(0xCB00_0000) | (sht_arith << 22) | (amt << 10), // sub (shifted)
        2 => base(0xAB00_0000) | (sht_arith << 22) | (amt << 10), // adds
        3 => base(0xEB00_0000) | (sht_arith << 22) | (amt << 10), // subs
        4 => base(0x8A00_0000) | (sht << 22) | (amt << 10), // and
        5 => base(0xAA00_0000) | (sht << 22) | (amt << 10), // orr
        6 => base(0xCA00_0000) | (sht << 22) | (amt << 10), // eor
        7 => base(0xEA00_0000) | (sht << 22) | (amt << 10), // ands
        8 => base(0x9A00_0000),                             // adc
        9 => base(0xDA00_0000),                             // sbc
        10 => base(0xBA00_0000),                            // adcs
        11 => base(0xFA00_0000),                            // sbcs
        12 => base(0x9B00_0000) | (31 << 10),               // mul
        13 => base(0x9B00_8000) | (rng.reg() << 10),        // msub
        14 => base(0x9AC0_0800),                            // udiv
        15 => base(0x9AC0_0C00),                            // sdiv
        16 => base(0x9A80_0000) | (cond << 12),             // csel
        17 => base(0x9A80_0400) | (cond << 12),             // csinc
        18 => base(0xDA80_0000) | (cond << 12),             // csinv
        19 => base(0xDA80_0400) | (cond << 12),             // csneg
        20 => (0xFA40_0000 | (rm << 16) | (cond << 12) | (rn << 5) | rng.below(16)), // ccmp reg
        23 => (0xFA40_0800 | (rng.below(32) << 16) | (cond << 12) | (rn << 5) | rng.below(16)), // ccmp imm
        21 => {
            // ubfm / sbfm
            let b = if rng.below(2) == 0 { 0xD340_0000 } else { 0x9340_0000 };
            b | (rng.below(64) << 16) | (rng.below(64) << 10) | (rn << 5) | rd
        }
        22 => 0x93C0_0000 | (rm << 16) | (rng.below(64) << 10) | (rn << 5) | rd, // extr
        _ => {
            // add/sub imm（シフト付き）、movz/movk/movn、dataproc1
            match rng.below(6) {
                0 => 0x9100_0000 | (rng.below(2) << 22) | (rng.below(4096) << 10) | (rn << 5) | rd,
                1 => 0xD100_0000 | (rng.below(2) << 22) | (rng.below(4096) << 10) | (rn << 5) | rd,
                2 => 0xB100_0000 | (rng.below(2) << 22) | (rng.below(4096) << 10) | (rn << 5) | rd,
                3 => 0xF100_0000 | (rng.below(2) << 22) | (rng.below(4096) << 10) | (rn << 5) | rd,
                4 => {
                    let b = [0xD280_0000, 0xF280_0000, 0x9280_0000][rng.below(3) as usize];
                    b | (rng.below(4) << 21) | (rng.below(65536) << 5) | rd
                }
                _ => {
                    let b = [0xDAC0_0000, 0xDAC0_0C00, 0xDAC0_0800, 0xDAC0_1000, 0xDAC0_1400]
                        [rng.below(5) as usize];
                    b | (rn << 5) | rd
                }
            }
        }
    }
}

/// ランダムプログラム（初期値ロード→DP列→全レジスタを結果領域へ）を
/// ループで繰り返し、インタプリタと JIT の最終状態が一致することを確認する。
/// フラグ（NZCV）の差異は dump_state の比較で拾う。
#[test]
fn jit_random_dp_equivalence() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for case in 0..60u32 {
        let mut prog: Vec<u32> = Vec::new();
        // x20 = データ領域（RAM_BASE+0x2000）、x21 = 結果領域（RESULT）
        prog.push(movz(20, 0x4000, 1));
        prog.push(0x9140_0000 | (2 << 10) | (20 << 5) | 20); // add x20, x20, #0x2000
        prog.push(movz(21, 0x4000, 1));
        prog.push(0x9140_0000 | (1 << 10) | (21 << 5) | 21); // add x21, x21, #0x1000
        // 初期値： データ領域から x0..x15 をロード
        for r in 0..16u32 {
            prog.push(0xF940_0000 | ((r * 8 / 8) << 10) | (20 << 5) | r); // ldr xr, [x20, #r*8]
        }
        // ループカウンタ x19 = 6（ブロック形成のため）
        prog.push(movz(19, 6, 0));
        let loop_start = prog.len() as i32;
        let n_dp = 24;
        for _ in 0..n_dp {
            if rng.below(2) == 0 {
                prog.push(rand_dp(&mut rng));
            } else {
                prog.push(rand_dp32(&mut rng));
            }
        }
        prog.push(0xD100_0000 | (1 << 10) | (19 << 5) | 19); // sub x19, x19, #1
        prog.push(subs_imm(19, 0)); // cmp x19, #0
        let idx = prog.len() as i32;
        prog.push(b_cond(1, idx, loop_start)); // b.ne loop
        // 結果： x0..x15 を結果領域へ
        for r in 0..16u32 {
            prog.push(str64(r, 21, r * 8));
        }
        prog.extend_from_slice(&HALT_TAIL);

        // データ領域にケースごとの初期値を置く
        let init: Vec<u64> = (0..16).map(|_| rng.next()).collect();
        let run = |jit: bool| -> (Vec<u8>, String) {
            let (mut m, mut c) = core_with(&prog);
            for (i, v) in init.iter().enumerate() {
                m.bus.write(RAM_BASE + 0x2000 + (i as u64) * 8, 8, *v).unwrap();
            }
            if jit {
                c.jit_enable(JitMode::Native);
            }
            // 上限つきで回す（ハング時はケース番号が残る）
            let mut halted = false;
            for _ in 0..2000 {
                let (o, _) = c.run_slice(&mut m.bus, 100_000).unwrap();
                if o != SliceOutcome::SliceExhausted {
                    halted = true;
                    break;
                }
            }
            assert!(halted, "case {case} jit={jit}: did not halt");
            (ram_dump(&mut m), c.dump_state())
        };
        let (ram_i, state_i) = run(false);
        let (ram_j, state_j) = run(true);
        assert_eq!(ram_i, ram_j, "case {case}: RAM differs");
        assert_eq!(state_i, state_j, "case {case}: core state differs");
    }
}

/// 回帰： 10バイト SLEB128 になる i64 定数（ビットマスク 0x8000...0）の
/// 読み戻し。パーサの符号拡張がシフト量オーバーフローで定数を化けさせ、
/// カーネルブートが cgroup_init でパニックした実バグの再発防止。
#[test]
fn jit_regression_sleb128_const() {
    // orr x4, x13, #0x8000000000000000 を含む最小プログラム（ループで形成させる）
    let prog: &[u32] = &[
        movz(20, 0x4000, 1),    // 0
        0x9140_0000 | (2 << 10) | (20 << 5) | 20, // 1: x20 = data
        0xF940_068D,            // 2: ldr x13, [x20, #8]
        movz(19, 6, 0),         // 3: counter
        0xB241_01A4,            // 4: loop: orr x4, x13, #1<<63
        0xD100_0000 | (1 << 10) | (19 << 5) | 19, // 5: sub x19, x19, #1
        subs_imm(19, 0),        // 6: cmp x19, #0
        b_cond(1, 7, 4),        // 7: b.ne loop
        movz(21, 0x4000, 1),    // 8
        0x9140_0000 | (1 << 10) | (21 << 5) | 21, // 9: x21 = RESULT
        str64(4, 21, 0),        // 10: str x4, [x21]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    let run = |jit: bool| -> u64 {
        let (mut m, mut c) = core_with(prog);
        m.bus.write(RAM_BASE + 0x2000 + 8, 8, 0x1234_5678_9ABC_DEF0).unwrap();
        if jit {
            c.jit_enable(JitMode::Native);
        }
        assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
        read64(&mut m, RESULT)
    };
    let want = 0x1234_5678_9ABC_DEF0u64 | (1u64 << 63);
    assert_eq!(run(false), want);
    assert_eq!(run(true), want);
}

// ---------- MMU フォルトの等価性 ----------

const L0: u64 = RAM_BASE + 0x10_0000;
const L1: u64 = RAM_BASE + 0x11_0000;

fn desc_block(pa: u64) -> u64 {
    pa | (1 << 10) | (3 << 8) | 0b01
}
fn desc_table(pa: u64) -> u64 {
    pa | 0b11
}
fn tcr_value() -> u64 {
    16 | (1 << 8) | (1 << 10) | (3 << 12) | (16 << 16) | (1 << 23) | (2 << 32)
}
fn write_mmu_config(machine: &mut Machine, ttbr0: u64) {
    machine.bus.write(RAM_BASE + 0x800, 8, ttbr0).unwrap();
    machine.bus.write(RAM_BASE + 0x808, 8, tcr_value()).unwrap();
    machine.bus.write(RAM_BASE + 0x810, 8, 0xFF).unwrap();
    machine
        .bus
        .write(RAM_BASE + 0x818, 8, 0x1122_3344_5566_7788)
        .unwrap();
}
fn put(machine: &mut Machine, addr: u64, value: u64) {
    machine.bus.write(addr, 8, value).unwrap();
}

/// P_FAULT_MAIN は MMU 有効化後に未マップ VA へストアしてフォルトを取り、
/// ハンドラが ESR/FAR を記録して継続する。JIT でも同じになること。
#[test]
fn jit_mmu_translation_fault_equiv() {
    let setup = |jit: bool| -> (Vec<u8>, String) {
        let (mut m, mut c) = core_with(P_FAULT_MAIN);
        load_words(&mut m, RAM_BASE + 0x2200, P_FAULT_HANDLER);
        put(&mut m, L0, desc_table(L1));
        put(&mut m, L1 + 8, desc_block(RAM_BASE));
        write_mmu_config(&mut m, L0);
        if jit {
            c.jit_enable(JitMode::Native);
        }
        assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
        (ram_dump(&mut m), c.dump_state())
    };
    let (ram_i, state_i) = setup(false);
    let (ram_j, state_j) = setup(true);
    assert_eq!(ram_i, ram_j);
    assert_eq!(state_i, state_j);
    // インタプリタ側の期待値（p2 の mmu_translation_fault と同じ）
    let (mut m, mut c) = core_with(P_FAULT_MAIN);
    load_words(&mut m, RAM_BASE + 0x2200, P_FAULT_HANDLER);
    put(&mut m, L0, desc_table(L1));
    put(&mut m, L1 + 8, desc_block(RAM_BASE));
    write_mmu_config(&mut m, L0);
    c.jit_enable(JitMode::Native);
    run_to_halt(&mut m, &mut c);
    let esr = read64(&mut m, RESULT);
    assert_eq!(esr >> 26, 0x25, "data abort EC");
    assert_eq!(esr & 0x3F, 0x05, "translation fault FSC");
    assert_eq!(read64(&mut m, RESULT + 8), 0x1_0000_0000, "FAR");
    assert_eq!(read64(&mut m, RESULT + 0x20), 0x600D, "continued past fault");
}

// ---------- 決定的実行： スナップショット復元 ----------

/// JIT有効で途中スナップショット→復元→再実行しても最終状態が一致する
/// （生成コードは派生状態として捨てられる、設計書 §5.5）。
#[test]
fn jit_snapshot_restore_determinism() {
    let prog = P_ALU;
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    // ブロックが形成される程度に進めてからスナップショット
    for _ in 0..50 {
        let (o, _) = c.run_slice(&mut m.bus, 7).unwrap();
        if o != SliceOutcome::SliceExhausted {
            break;
        }
    }
    let saved = c.save_state();
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    let dump1 = ram_dump(&mut m);
    let state1 = c.dump_state();

    c.load_state(&saved).unwrap();
    // 復元後は RAM も巻き戻す必要がある： 結果領域だけ戻すのではなく、
    // 別マシンで最初から同じ手順を踏む
    let (mut m2, mut c2) = core_with(prog);
    c2.jit_enable(JitMode::Native);
    for _ in 0..50 {
        let (o, _) = c2.run_slice(&mut m2.bus, 7).unwrap();
        if o != SliceOutcome::SliceExhausted {
            break;
        }
    }
    let saved2 = c2.save_state();
    assert_eq!(saved, saved2, "同じ実行点のスナップショットが一致しない");
    assert_eq!(run_to_halt(&mut m2, &mut c2), SliceOutcome::Halted);
    assert_eq!(ram_dump(&mut m2), dump1);
    assert_eq!(c2.dump_state(), state1);
}

// ---------- Bitfield（BFXIL）回帰 ----------

// Unicorn 2.1.4 の実測で生成した Bitfield 検証ベクタ（57 件）
// (命令ワード, Rn の初期値, Rd の初期値, 実行後の Rd)
const BF_VECTORS: &[(u32, u64, u64, u64)] = &[
    (0xb3485c20, 0x7d81d544bb08d0dc, 0x5a486531020173e0, 0x5a486531020108d0),
    (0xb3507c20, 0x3440b0841534f73a, 0x2c21a4b6c51a1990, 0x2c21a4b6c51a1534),
    (0xb3430c20, 0xfd9ca09719a06ba0, 0xd57b64f787280717, 0xd57b64f787280716),
    (0xb3400020, 0x34262e598f6d470d, 0x2d0705275f3f9a0c, 0x2d0705275f3f9a0d),
    (0xb340fc20, 0xa484f1748d2ab540, 0xe15dd35f55dc1ef1, 0xa484f1748d2ab540),
    (0xb3454420, 0x5f27112a0563b46b, 0x1376fc15a0aa0120, 0x1376fc15a0aa1da3),
    (0xb3410420, 0x97cf927fe49ba9ed, 0x5f3d5012f8a8802f, 0x5f3d5012f8a8802e),
    (0xb360fc20, 0xe4ff5cd52e606442, 0xf02891c9b0ecd31f, 0xf02891c9e4ff5cd5),
    (0x33085c20, 0x96f6ebf160890d93, 0x77a35c3a021be31f, 0x00000000021b890d),
    (0x33107c20, 0x8d43c942802afab2, 0x6625029af578d8ed, 0x00000000f578802a),
    (0x33030c20, 0x00a1c69e323b0ef9, 0x4bfa882290acc7a9, 0x0000000090acc7a9),
    (0x33000020, 0x449c96c4e47be022, 0x29aaf9b1c8f1b0e4, 0x00000000c8f1b0e4),
    (0x33007c20, 0x0b8670cc7fc5fb8e, 0xb5755b6f92b043d3, 0x000000007fc5fb8e),
    (0x33054420, 0x1405dc3a332b333c, 0x0463893efc6ae0e5, 0x00000000fc6af999),
    (0x33010420, 0xd9604d41eed966b0, 0xfc13609af52b1617, 0x00000000f52b1616),
    (0x93401c20, 0x935e320b435354c1, 0x3005169796f26acb, 0xffffffffffffffc1),
    (0x93497820, 0x33cee0b663141804, 0x8ac606ad9b6f2b16, 0xfffffffffff18a0c),
    (0x93450820, 0xc5a6eeeffa50595d, 0x21edafa6388b6bc5, 0xe800000000000000),
    (0x934a1020, 0xb0099b6a03e6cc18, 0x117bd4e6c6d836a7, 0xfe00000000000000),
    (0x93471820, 0x7320887f0d8fa442, 0x3ae35e333df8078a, 0x8400000000000000),
    (0x937f0020, 0xa55c08b77b458238, 0x9d24fbdc47af4800, 0x0000000000000000),
    (0x934c2c20, 0x28205af37c9a6a91, 0xc4298b58ecb24e7e, 0xa910000000000000),
    (0x13001c20, 0xeccd3f2800446cf0, 0x3ba2b94abfa4fc06, 0x00000000fffffff0),
    (0x13097820, 0x5aa819b8d2114dbb, 0xfedc7b332e3904b1, 0x00000000ffe908a6),
    (0x13050820, 0x547289de824e5a3e, 0x2f88b732d761ae0f, 0x00000000f0000000),
    (0x130a1020, 0xad643c243d66a0c8, 0xd4b6d94ff23e31c2, 0x0000000002000000),
    (0x13071820, 0x0918d60b1f6a71e8, 0x974ca429ae931132, 0x00000000d0000000),
    (0x131f0020, 0x5bfbbd2a1924fb8a, 0xaa59b064e6d3b077, 0x0000000000000000),
    (0x130c2c20, 0xa1917604ffbf5b87, 0xed59bd3a9fda995e, 0x00000000b8700000),
    (0xb3401c20, 0x2300957faed4914f, 0x0d6ba23fa09cf0fa, 0x0d6ba23fa09cf04f),
    (0xb3497820, 0x4f1cba7b79bbcb92, 0xbcbb4426db2283c5, 0xbcbb4426db3cdde5),
    (0xb3450820, 0x9449ac51d724c015, 0x8ed67cd1a5f5e1ca, 0xaed67cd1a5f5e1ca),
    (0xb34a1020, 0x8282e5e194b3b8c4, 0x062277103c859b1e, 0x012277103c859b1e),
    (0xb3471820, 0xd25a061146d6a8b2, 0xe37ac6e83a46eea5, 0x657ac6e83a46eea5),
    (0xb37f0020, 0x698036be355ca022, 0x8efd03374559f614, 0x8efd03374559f614),
    (0xb34c2c20, 0x3e23d41d9340198f, 0x4787675c685fe4a1, 0x98f7675c685fe4a1),
    (0x33001c20, 0x2ada129f3ec8d3fa, 0x2f8fa4ffcd063312, 0x00000000cd0633fa),
    (0x33097820, 0x6aac44fe0c4a5733, 0x82d424a91cc24875, 0x000000001cc6252b),
    (0x33050820, 0x57a19ff2625c245a, 0x49b7d6184f931287, 0x0000000057931287),
    (0x330a1020, 0xcd9c269474c3645c, 0xf6b2f035f152a822, 0x00000000f712a822),
    (0x33071820, 0xc0b4d141a68e2b29, 0xf23fc809c5daa6a8, 0x0000000053daa6a8),
    (0x331f0020, 0x9f33f63df0b7eb1c, 0xaf1924501352e546, 0x000000001352e544),
    (0x330c2c20, 0x19cd8eaba16497b3, 0x69c6c22f8fb3ed80, 0x000000007b33ed80),
    (0xd3401c20, 0xb9e67eff61eafdc0, 0x6e3c7fa95ba41b6f, 0x00000000000000c0),
    (0xd3497820, 0x6b8cb00840ab657b, 0xafc2067170cfe7ab, 0x00000000002055b2),
    (0xd3450820, 0x6c57bfe8bfe79136, 0xe912e714b97474ff, 0x3000000000000000),
    (0xd34a1020, 0xe89fb1e659a22955, 0xf6117d47f5eead8f, 0x0540000000000000),
    (0xd3471820, 0x7ede13b813856565, 0x5381f8079ebf138a, 0xca00000000000000),
    (0xd37f0020, 0x6bb8c842d3ebf5b5, 0xa3c7e13d9ee277e2, 0x0000000000000002),
    (0xd34c2c20, 0x028baac2d52383f5, 0x1028ba7650c482ad, 0x3f50000000000000),
    (0x53001c20, 0xa734f2da25d83606, 0x4f8d1501c5e5e60e, 0x0000000000000006),
    (0x53097820, 0xe92e4a1be620c7e2, 0xab1fed62cb94d518, 0x0000000000331063),
    (0x53050820, 0x38fa4fb3e1c69d94, 0xa27a41a9a5fb7cb5, 0x0000000020000000),
    (0x530a1020, 0x72067a052ae0238d, 0xfbb83372ad2f6833, 0x0000000003400000),
    (0x53071820, 0x85bf059e057a4bd1, 0x3681603dc3182915, 0x00000000a2000000),
    (0x531f0020, 0x8f72ee267f4af87a, 0x37497f0a5a4fc646, 0x0000000000000000),
    (0x530c2c20, 0xe2a82da3d5ce92ac, 0x698ed15f13066c8b, 0x000000002ac00000),
];

/// Bitfield 命令（SBFM/BFM/UBFM）の意味論を Unicorn 実測ベクタで固定する。
/// 旧実装は BFM 抽出形（BFXIL）の挿入先を immr とする誤りがあり、抽出形の
/// 宛先位置は opc によらず 0 が正しい。インタプリタと JIT の両方で検証する
/// （JIT 側はループで繰り返してブロック形成させ、翻訳経路を通す）。
#[test]
fn jit_bitfield_vectors() {
    fn build_const(prog: &mut Vec<u32>, rd: u32, v: u64) {
        prog.push(movz(rd, (v & 0xFFFF) as u32, 0));
        prog.push(movk(rd, ((v >> 16) & 0xFFFF) as u32, 1));
        prog.push(movk(rd, ((v >> 32) & 0xFFFF) as u32, 2));
        prog.push(movk(rd, ((v >> 48) & 0xFFFF) as u32, 3));
    }
    for &(word, src, dst, expected) in BF_VECTORS {
        let mut prog: Vec<u32> = Vec::new();
        prog.push(movz(3, 0x1000, 0)); // x3 = 0x1000
        prog.push(movk(3, 0x4000, 1)); // x3 = RESULT (0x4000_1000)
        build_const(&mut prog, 1, src); // x1 = src (Rn)
        prog.push(movz(4, 8, 0)); // x4 = ループ回数
        let loop_head = prog.len() as i32;
        build_const(&mut prog, 0, dst); // x0 = dst (Rd)
        prog.push(word); // 対象の Bitfield 命令
        prog.push(0xF100_0484); // subs x4, x4, #1
        let bidx = prog.len() as i32;
        prog.push(b_cond(1, bidx, loop_head)); // b.ne loop_head
        prog.push(str64(0, 3, 0)); // str x0, [x3]
        prog.extend_from_slice(&HALT_TAIL);

        // インタプリタ
        let (mut m1, mut c1) = core_with(&prog);
        assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
        assert_eq!(
            read64(&mut m1, RESULT),
            expected,
            "interpreter: word={word:#010x} src={src:#x} dst={dst:#x}"
        );
        // JIT（Native）
        let (mut m2, mut c2) = core_with(&prog);
        c2.jit_enable(JitMode::Native);
        assert_eq!(run_to_halt(&mut m2, &mut c2), SliceOutcome::Halted);
        assert_eq!(
            read64(&mut m2, RESULT),
            expected,
            "jit: word={word:#010x} src={src:#x} dst={dst:#x}"
        );
        let st = c2.jit_stats().unwrap();
        assert!(
            st.insns_executed > 0,
            "JITが使われていない: word={word:#010x} formed={}",
            st.formed
        );
    }
}

// ---------- 第3段： 精密無効化と内容キャッシュ再利用 ----------

/// 第3段テスト共通の骨格： ループ本体（idx 3..6）を2フェーズ実行し、
/// フェーズ間に SYS 命令（idx 13）を1回だけ実行する。ループのブロックが
/// 形成された後、その SYS 命令がブロックをどう扱ったかを統計で見る。
/// operand_setup は x22 へのオペランド構築（idx 11, 12）。
fn stage3_skeleton(operand_setup: [u32; 2], sys_word: u32) -> Vec<u32> {
    vec![
        movz(19, 0, 0),              // 0: i = 0
        movz(20, 0, 0),              // 1: phase = 0
        movz(0, 0, 0),               // 2: acc = 0
        add_imm(0, 0, 1),            // 3: LOOP: acc += 1
        add_imm(19, 19, 1),          // 4: i += 1
        subs_imm(19, 20),            // 5: cmp i, #20
        b_cond(0xB, 6, 3),           // 6: b.lt LOOP
        subs_imm(20, 1),             // 7: cmp phase, #1
        b_cond(0, 8, 16),            // 8: b.eq DONE
        movz(20, 1, 0),              // 9: phase = 1
        movz(19, 0, 0),              // 10: i = 0
        operand_setup[0],            // 11
        operand_setup[1],            // 12
        sys_word,                    // 13: SYS（TLBI / IC）
        b(14, 3),                    // 14: b LOOP
        0xD503_201F,                 // 15: nop
        movz(3, 0x4000, 1),          // 16: DONE: x3 = RAM_BASE
        str64(0, 3, 0x1000),         // 17: str acc -> RESULT
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ]
}

fn run_stage3(prog: &[u32]) -> goma_core::cpu::arm64::jit::JitStats {
    // インタプリタでも同じ結果（acc = 40）になることを先に確認する
    let (mut m1, mut c1) = core_with(prog);
    assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
    assert_eq!(read64(&mut m1, RESULT), 40, "interpreter: acc");
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 40, "jit: acc");
    c.jit_stats().unwrap()
}

/// 第3段： VA単位 TLBI が無関係なページを指した場合、形成済みブロックは
/// 落ちず、エポックも進まない（再形成ゼロ）。
/// なお骨格ではループ脱出路（idx 7）のブロックも通常のホットネスで
/// 形成されるため、formed は「ループ本体＋脱出路」の2になる。再形成が
/// ゼロであることは formed_reform / form_reuse_hits で判定する。
#[test]
fn jit_stage3_tlbi_va_unrelated_page_keeps_block() {
    // x22 = 0x12345（VA 0x1234_5000 のページ。プログラムとは無関係）
    let prog = stage3_skeleton([movz(22, 0x2345, 0), movk(22, 0x1, 1)], 0xD508_83F6);
    let st = run_stage3(&prog);
    assert_eq!(st.epoch_bumps, 0, "VA単位 TLBI でエポックが進んだ: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.tlbi_precise_dropped, 0, "無関係ページでブロックが落ちた: {st:?}");
    assert_eq!(st.formed_reform, 0, "再形成が起きた: {st:?}");
    assert_eq!(st.form_reuse_hits, 0, "再形成（再利用）が起きた: {st:?}");
    assert_eq!(st.formed, 2, "想定外の形成内訳: {st:?}");
}

/// 第3段： VA単位 TLBI がブロック自身のページを指した場合、そのブロック
/// だけが落ち、再形成は内容キャッシュ再利用で賄われる（parse／再コンパイル
/// なし）。エポックは進まない。
#[test]
fn jit_stage3_tlbi_va_own_page_drops_and_reuses() {
    // x22 = 0x40000（VA 0x4000_0000 = プログラムのページ）
    let prog = stage3_skeleton([movz(22, 0, 0), movk(22, 0x4, 1)], 0xD508_83F6);
    let st = run_stage3(&prog);
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.tlbi_precise_dropped, 1, "自ページのブロックが落ちていない: {st:?}");
    assert_eq!(st.epoch_bumps, 0);
    assert_eq!(st.formed_reform, 1, "ループ本体の再形成が記録されていない: {st:?}");
    assert_eq!(st.form_reuse_hits, 1, "再形成で内容再利用が効いていない: {st:?}");
}

/// 第3段： 全体 TLBI（VMALLE1IS）は従来どおりエポックを進める。
/// その場合も再形成は内容キャッシュ再利用で賄われる。
#[test]
fn jit_stage3_tlbi_all_still_bumps_epoch_and_reuses() {
    let prog = stage3_skeleton([movz(22, 0, 0), movz(23, 0, 0)], 0xD508_831F);
    let st = run_stage3(&prog);
    assert_eq!(st.epoch_bumps, 1, "全体 TLBI でエポックが進んでいない: {st:?}");
    assert_eq!(st.tlbi_precise_events, 0);
    assert_eq!(st.formed_reform, 1, "エポック前進後の再形成が記録されていない: {st:?}");
    assert_eq!(st.form_reuse_hits, 1, "エポック前進後の再形成で再利用が効いていない: {st:?}");
}

/// 第3段： IC IVAU は「このVAの命令が変わった可能性」の合図として、
/// 該当ページのブロックだけを落とす（別名経由の自己書き換え対策）。
#[test]
fn jit_stage3_ic_ivau_drops_own_page() {
    // x22 = 0x4000_0000（プログラム先頭のVAそのもの）
    let prog = stage3_skeleton([movz(22, 0, 0), movk(22, 0x4000, 1)], 0xD508_7536);
    let st = run_stage3(&prog);
    assert_eq!(st.tlbi_precise_dropped, 1, "IC IVAU で自ページのブロックが落ちていない: {st:?}");
    assert_eq!(st.epoch_bumps, 0);
    assert_eq!(st.formed_reform, 1);
    assert_eq!(st.form_reuse_hits, 1);
}

/// 第3段の回帰： Host モードで、内容キャッシュ（modules）が同じ Rc を
/// 保持していても jit_host_register で host_ready が立ち、ブロックが
/// 実行可能になること。Cell 化前の実装は Rc::get_mut で書いていたため、
/// modules 導入後は get_mut が常に None を返し、Host モードでブロックが
/// 一切実行されなくなった（measure-jit で runs≈0 として観測された実バグ）。
#[test]
fn jit_stage3_host_register_marks_ready_despite_module_cache() {
    let prog = stage3_skeleton([movz(22, 0x2345, 0), movk(22, 0x1, 1)], 0xD508_83F6);
    let (mut m, mut c) = core_with(&prog);
    c.jit_enable(JitMode::Host);
    // ホスト側コンパイルを一切サービスしないまま最後まで走らせる。
    // ブロックは形成されるが未準備のため全て decline され、実行は
    // インタプリタが担う（host_invoke には到達しない）。
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 40);
    let loop_pc = RAM_BASE + 3 * 4;
    // 形成済みだが未準備： chain_lookup は None
    assert_eq!(c.jit_chain_lookup(loop_pc, 100_000), None);
    let mut registered = Vec::new();
    while let Some((id, _)) = c.jit_pending() {
        c.jit_host_register(id, true);
        registered.push(id);
    }
    assert!(!registered.is_empty(), "形成済みブロックが pending に無い");
    // 登録後はループブロックが実行可能になっていること
    let id = c.jit_chain_lookup(loop_pc, 100_000).expect(
        "host_register 後もブロックが未準備のまま（内容キャッシュとの相互作用バグ）",
    );
    assert!(registered.contains(&id));
}

// ---------- 第4段： TLBI ASIDE1 の精密無効化 ----------

/// 第4段テスト用の MMU 有効化プレフィクス（P_MMU_MAIN と同じ手順。
/// TTBR0 は write_mmu_config で RAM_BASE+0x800 から読む）。
const MMU_ENABLE_PREFIX: &[u32] = &[
    0xD2A80009, // movz x9, #0x4000, lsl #16
    0xF9440120, // ldr x0, [x9, #0x800]  ; ttbr0
    0xD5182000, // msr ttbr0_el1, x0
    0xF9440520, // ldr x0, [x9, #0x808]  ; tcr
    0xD5182040, // msr tcr_el1, x0
    0xF9440920, // ldr x0, [x9, #0x810]  ; mair
    0xD518A200, // msr mair_el1, x0
    0xD5381000, // mrs x0, sctlr_el1
    0xB2400000, // orr x0, x0, #1
    0xD5181000, // msr sctlr_el1, x0
    0xD5033FDF, // dsb sy
];

/// SYS 命令ワード（手計算。デコード位置は decode.rs の exec_system と同じ）：
/// - ASIDE1IS： SYS #0, c8, c3, 2, x22（op1=0, CRn=8, CRm=3, op2=2）
/// - ASIDE1：   SYS #0, c8, c7, 2, x22（op1=0, CRn=8, CRm=7, op2=2）
/// 既知の VAALE1IS（0xD508_83F6、CRm=3/op2=7）から op2 と CRm だけを
/// 変えたもので、ヒストグラムの該当欄でエンコーディングも検証する。
const SYS_ASIDE1IS: u32 = 0xD508_8356;
const SYS_ASIDE1: u32 = 0xD508_8756;

/// MMU有効（ASID付きTTBR0）で stage3 骨格を実行する。インタプリタでも
/// acc=40 になることを先に確認し、JIT統計を返す。
/// コードページの descriptor： desc_block は nG=0（global）なので、
/// 非 global にするには bit 11（nG）を立てる。Linux ではユーザ写像が
/// 非 global、カーネル写像が global である。
fn run_stage4_mmu(
    asid: u64,
    operand_setup: [u32; 2],
    sys_word: u32,
    non_global: bool,
) -> goma_core::cpu::arm64::jit::JitStats {
    let setup = |jit: bool| -> (Machine, Arm64Core) {
        let mut prog: Vec<u32> = MMU_ENABLE_PREFIX.to_vec();
        prog.extend_from_slice(&stage3_skeleton(operand_setup, sys_word));
        let (mut m, mut c) = core_with(&prog);
        put(&mut m, L0, desc_table(L1));
        let code_desc = if non_global {
            desc_block(RAM_BASE) | (1 << 11)
        } else {
            desc_block(RAM_BASE)
        };
        put(&mut m, L1 + 8, code_desc);
        write_mmu_config(&mut m, L0 | (asid << 48));
        if jit {
            c.jit_enable(JitMode::Native);
        }
        (m, c)
    };
    let (mut m1, mut c1) = setup(false);
    assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
    assert_eq!(read64(&mut m1, RESULT), 40, "interpreter: acc");
    let (mut m, mut c) = setup(true);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 40, "jit: acc");
    c.jit_stats().unwrap()
}

/// 第5段： TLBI ASIDE1IS のオペランド ASID が形成時 ASID と一致すれば、
/// そのブロックに「要再検証」の印が付き、次回ディスパッチ時に現在の
/// コードバイトと照合される。コードが変わっていなければ印を外して
/// そのまま実行する（落下・再形成なし。第4段までの挙動＝落下＋内容
/// キャッシュ再利用は、第5段でこの形に置き換えた）。
#[test]
fn jit_stage5_tlbi_aside1is_matching_marks_and_revalidates() {
    // 形成時 ASID=7、オペランド x22 = 7 << 48
    let st = run_stage4_mmu(7, [movz(22, 0, 0), movk(22, 7, 3)], SYS_ASIDE1IS, true);
    assert_eq!(st.tlbi_hist[3 * 8 + 2], 1, "ASIDE1IS のエンコーディングが違う: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.reval_marked, 1, "一致ASIDのブロックに印が付いていない: {st:?}");
    assert_eq!(st.reval_checked, 1, "印付きブロックの照合が走っていない: {st:?}");
    assert_eq!(st.reval_mismatch, 0, "同一コードなのに不一致と判定された: {st:?}");
    assert_eq!(st.tlbi_precise_dropped, 0, "ASIDE1 でブロックが落ちた（第5段では落とさない）: {st:?}");
    // MMU有効化の TCR/MAIR/SCTLR 書き込みで3回進むのが前提。
    // ASIDE1 自体は精密無効化のためエポックを進めない。
    assert_eq!(st.epoch_bumps, 3, "ASIDE1精密化でエポックが進んだ: {st:?}");
    assert_eq!(st.formed_reform, 0, "再形成が起きた（照合で維持されるはず）: {st:?}");
    assert_eq!(st.form_reuse_hits, 0, "内容再利用が起きた: {st:?}");
}

/// 第4段： TLBI ASIDE1IS のオペランド ASID が形成時 ASID と違えば、
/// ブロックは落ちず、エポックも進まない（再形成ゼロ）。
#[test]
fn jit_stage4_tlbi_aside1is_other_keeps() {
    // 形成時 ASID=7、オペランド x22 = 8 << 48
    let st = run_stage4_mmu(7, [movz(22, 0, 0), movk(22, 8, 3)], SYS_ASIDE1IS, true);
    assert_eq!(st.tlbi_hist[3 * 8 + 2], 1, "ASIDE1IS のエンコーディングが違う: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.tlbi_precise_dropped, 0, "別ASIDでブロックが落ちた: {st:?}");
    assert_eq!(st.reval_marked, 0, "別ASIDで印が付いた: {st:?}");
    assert_eq!(st.reval_checked, 0, "照合が走った: {st:?}");
    assert_eq!(st.epoch_bumps, 3, "MMU有効化の3回以外にエポックが進んだ: {st:?}");
    assert_eq!(st.formed_reform, 0, "再形成が起きた: {st:?}");
    assert_eq!(st.form_reuse_hits, 0, "再形成（再利用）が起きた: {st:?}");
}

/// 第5段： 非IS形の TLBI ASIDE1（CRm=7, op2=2）でも、一致ASIDの
/// ブロックに印が付き、照合で維持される（落下・再形成なし）。
#[test]
fn jit_stage5_tlbi_aside1_non_is_matching_marks_and_revalidates() {
    let st = run_stage4_mmu(7, [movz(22, 0, 0), movk(22, 7, 3)], SYS_ASIDE1, true);
    assert_eq!(st.tlbi_hist[7 * 8 + 2], 1, "ASIDE1 のエンコーディングが違う: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.reval_marked, 1, "一致ASIDのブロックに印が付いていない: {st:?}");
    assert_eq!(st.reval_checked, 1, "印付きブロックの照合が走っていない: {st:?}");
    assert_eq!(st.reval_mismatch, 0, "同一コードなのに不一致と判定された: {st:?}");
    assert_eq!(st.tlbi_precise_dropped, 0, "ASIDE1 でブロックが落ちた: {st:?}");
    assert_eq!(st.epoch_bumps, 3, "MMU有効化の3回以外にエポックが進んだ: {st:?}");
    assert_eq!(st.formed_reform, 0);
    assert_eq!(st.form_reuse_hits, 0);
}

/// 第4段改訂： コードページの変換が global（nG=0）の場合、その
/// ブロックは台帳に載らず、ASIDE1 では印も付かない。ARM ARM： ASIDE1 は
/// その ASID の非 global エントリだけを無効化し、global エントリは
/// ASID を問わず残る。Linux のカーネル写像は global であるため、
/// カーネルコードのブロックが ASID ごとに分割されることはない。
#[test]
fn jit_stage4_tlbi_aside1_global_page_keeps() {
    // 形成時 ASID=7、オペランド x22 = 7 << 48。コードページは global。
    let st = run_stage4_mmu(7, [movz(22, 0, 0), movk(22, 7, 3)], SYS_ASIDE1IS, false);
    assert_eq!(st.tlbi_hist[3 * 8 + 2], 1, "ASIDE1IS のエンコーディングが違う: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.tlbi_precise_dropped, 0, "globalページのブロックが落ちた: {st:?}");
    assert_eq!(st.reval_marked, 0, "globalページのブロックに印が付いた: {st:?}");
    assert_eq!(st.reval_checked, 0, "照合が走った: {st:?}");
    assert_eq!(st.epoch_bumps, 3, "MMU有効化の3回以外にエポックが進んだ: {st:?}");
    assert_eq!(st.formed_reform, 0, "再形成が起きた: {st:?}");
    assert_eq!(st.form_reuse_hits, 0, "再形成（再利用）が起きた: {st:?}");
}

/// 第4段： MMU無効時に形成したブロックは ASID を持たず、ASIDE1 の
/// 対象外になる（印を付けない・落とさない・エポックも進めない）。
/// 恒等写像レジームには TLB エントリが無いため、これが正しい。
#[test]
fn jit_stage4_tlbi_aside1_mmu_off_keeps() {
    // MMU無効の stage3 骨格そのまま。オペランド x22 = 7 << 48。
    let prog = stage3_skeleton([movz(22, 0, 0), movk(22, 7, 3)], SYS_ASIDE1IS);
    let st = run_stage3(&prog);
    assert_eq!(st.tlbi_hist[3 * 8 + 2], 1, "ASIDE1IS のエンコーディングが違う: {st:?}");
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.tlbi_precise_dropped, 0, "MMU無効のブロックが落ちた: {st:?}");
    assert_eq!(st.reval_marked, 0, "MMU無効のブロックに印が付いた: {st:?}");
    assert_eq!(st.reval_checked, 0, "照合が走った: {st:?}");
    assert_eq!(st.epoch_bumps, 0);
    assert_eq!(st.formed_reform, 0, "再形成が起きた: {st:?}");
}

// ---------- 第5段： ASIDE1 の「要再検証」照合 ----------

/// 第5段テスト用の MMU 有効・非 global コードページでの実行。
/// prog は MMU_ENABLE_PREFIX を含む完全なプログラム。
/// 途中で止めて RAM を直接書き換え、ASIDE1 をテスト側から発行する
/// ための、run_stage4_mmu の手動版（途中で制御を返す）。
fn run_stage5_mmu_manual(prog: &[u32]) -> (Machine, Arm64Core) {
    let (mut m, mut c) = core_with(prog);
    put(&mut m, L0, desc_table(L1));
    put(&mut m, L1 + 8, desc_block(RAM_BASE) | (1 << 11));
    write_mmu_config(&mut m, L0 | (7 << 48));
    c.jit_enable(JitMode::Native);
    (m, c)
}

/// 第5段： 印付きブロックのコードバイトが ASIDE1 後に変わっていたら、
/// 次回ディスパッチ時の照合で不一致となり、ブロックは落とされて
/// インタプリタが新コードを実行する（再形成は新バイト列から）。
/// 陳腐化した古いブロックが実行されないことの直接の証拠。
/// 書き換えはテスト側から RAM へ直接行う（ゲストのストア経路だと
/// jit_note_store が先にブロックを落としてしまい、照合を検証できない）。
#[test]
fn jit_stage5_tlbi_aside1_mismatch_drops_and_reforms() {
    // 本体： 100回ループで acc += 1。MMU_ENABLE_PREFIX(11語) の後。
    // LOOP は idx 13（add_imm がループ先頭のリーダ）。
    let mut prog: Vec<u32> = MMU_ENABLE_PREFIX.to_vec();
    prog.extend_from_slice(&[
        movz(19, 0, 0),          // 11: i = 0
        movz(0, 0, 0),           // 12: acc = 0
        add_imm(0, 0, 1),        // 13: LOOP: acc += 1
        add_imm(19, 19, 1),      // 14: i += 1
        subs_imm(19, 100),       // 15: cmp i, #100
        b_cond(0xB, 16, 13),     // 16: b.lt LOOP
        movz(3, 0x4000, 1),      // 17: x3 = RAM_BASE
        str64(0, 3, 0x1000),     // 18: str acc -> RESULT
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ]);
    // 対照： インタプリタで書き換えなしなら acc == 100。
    let (mut m0, mut c0) = core_with(&prog);
    put(&mut m0, L0, desc_table(L1));
    put(&mut m0, L1 + 8, desc_block(RAM_BASE) | (1 << 11));
    write_mmu_config(&mut m0, L0 | (7 << 48));
    assert_eq!(run_to_halt(&mut m0, &mut c0), SliceOutcome::Halted);
    assert_eq!(read64(&mut m0, RESULT), 100, "interpreter: acc");

    let (mut m, mut c) = run_stage5_mmu_manual(&prog);
    // ループブロックが形成されるまで小さいスライスで進める
    // （100回ループの途中で止まる。形成は4回目の訪問で起きる）。
    let mut formed = false;
    for _ in 0..100 {
        let (o, _) = c.run_slice(&mut m.bus, 64).unwrap();
        if c.jit_stats().unwrap().formed >= 1 {
            formed = true;
            break;
        }
        assert_eq!(o, SliceOutcome::SliceExhausted, "形成前に終了した");
    }
    assert!(formed, "ループブロックが形成されなかった");
    // ループ本体の acc += 1 を acc += 2 に書き換え（RAM へ直接）。
    load_words(&mut m, RAM_BASE + 13 * 4, &[add_imm(0, 0, 2)]);
    // ASIDE1IS（ASID 7）をテスト側から発行し、ブロックに印を付ける。
    c.jit_tlbi(3, 2, 7u64 << 48);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    let st = c.jit_stats().unwrap();
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.reval_marked, 1, "一致ASIDのブロックに印が付いていない: {st:?}");
    assert_eq!(st.reval_checked, 1, "印付きブロックの照合が走っていない: {st:?}");
    assert_eq!(st.reval_mismatch, 1, "変わったコードが不一致と判定されていない: {st:?}");
    assert_eq!(st.tlbi_precise_dropped, 0, "ASIDE1 でブロックが落ちた: {st:?}");
    assert_eq!(st.epoch_bumps, 3, "MMU有効化の3回以外にエポックが進んだ: {st:?}");
    assert_eq!(st.formed, 2, "再形成されていない: {st:?}");
    assert_eq!(st.formed_reform, 1, "再形成が記録されていない: {st:?}");
    assert_eq!(st.form_reuse_hits, 0, "変わった内容で再利用が起きた: {st:?}");
    // 書き換え前の反復は acc+=1、書き換え後は acc+=2 で進むため、
    // 最終 acc は旧コードのみの100より大きく、新コードのみの200より小さい。
    // 100ちょうどなら古いブロックがそのまま実行されたことになる。
    let acc = read64(&mut m, RESULT);
    assert!(acc > 100 && acc < 200, "新コードが実行されていない: acc={acc}");
}

/// 第5段： Host モードでは、要再検証の印が付いたブロックは
/// jit_chain_lookup から返さない。連結経由では照合が走らないため、
/// 未検証のまま Host 側で実行されるのを防ぐ（制御は Rust 側
/// ディスパッチに戻り、そこで照合される）。
/// プログラムは SYS（ASIDE1IS）の後にループへ戻らず halt するため、
/// halt 時点で印は残ったまま（reval_checked == 0）になる。
#[test]
fn jit_stage5_host_chain_lookup_skips_marked_block() {
    // 本体： 20回ループの後に ASIDE1IS を発行して halt。LOOP は idx 13。
    let mut prog: Vec<u32> = MMU_ENABLE_PREFIX.to_vec();
    prog.extend_from_slice(&[
        movz(19, 0, 0),          // 11: i = 0
        movz(0, 0, 0),           // 12: acc = 0
        add_imm(0, 0, 1),        // 13: LOOP: acc += 1
        add_imm(19, 19, 1),      // 14: i += 1
        subs_imm(19, 20),        // 15: cmp i, #20
        b_cond(0xB, 16, 13),     // 16: b.lt LOOP
        movz(22, 0, 0),          // 17: x22 = 0
        movk(22, 7, 3),          // 18: x22 = 7 << 48
        SYS_ASIDE1IS,            // 19: tlbi aside1is, x22
        movz(3, 0x4000, 1),      // 20: x3 = RAM_BASE
        str64(0, 3, 0x1000),     // 21: str acc -> RESULT
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ]);
    let (mut m, mut c) = core_with(&prog);
    put(&mut m, L0, desc_table(L1));
    put(&mut m, L1 + 8, desc_block(RAM_BASE) | (1 << 11));
    write_mmu_config(&mut m, L0 | (7 << 48));
    c.jit_enable(JitMode::Host);
    // ホスト側コンパイルを一切サービスしないまま最後まで走らせる。
    // ブロックは形成されるが未準備のため全て decline され、実行は
    // インタプリタが担う。SYS はインタプリタ経由で印を付ける。
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 20);
    let st = c.jit_stats().unwrap();
    assert_eq!(st.tlbi_precise_events, 1);
    assert_eq!(st.reval_marked, 1, "一致ASIDのブロックに印が付いていない: {st:?}");
    assert_eq!(st.reval_checked, 0, "halt までに照合が走った: {st:?}");
    // コンパイルを登録して host_ready を立てても、印付きブロックは
    // 連結照会から返ってこないこと。
    let mut registered = Vec::new();
    while let Some((id, _)) = c.jit_pending() {
        c.jit_host_register(id, true);
        registered.push(id);
    }
    assert!(!registered.is_empty(), "形成済みブロックが pending に無い");
    let loop_pc = RAM_BASE + 13 * 4;
    assert_eq!(
        c.jit_chain_lookup(loop_pc, 100_000),
        None,
        "要再検証のブロックが連結照会から返った"
    );
}

// ---------- 第6段： タイマ満期をまたぐブロックの辞退 ----------

/// 第6段のテスト用プログラム： セットアップ7命令＋50命令ループ×20回。
/// 満期（CVAL）は10周目の途中に置く。割り込みハンドラは ELR_EL1 を
/// RESULT に書いて停止する（VBAR+0x280 = RAM_BASE+0x2280）。
/// 戻り値： (メインのプログラム, ハンドラ)。
fn timer_crossing_program() -> (Vec<u32>, [u32; 5]) {
    let mut prog: Vec<u32> = vec![
        movz(1, 0x1000, 0),  // 0: x1 = 0x1000
        movk(1, 0x4000, 1),  // 1: x1 = RESULT (0x40001000)
        movz(10, 0x2000, 0), // 2: x10 = 0x2000
        movk(10, 0x4000, 1), // 3: x10 = VBAR (0x40002000)
        0xD518_C00A,         // 4: msr vbar_el1, x10
        movz(2, 20, 0),      // 5: x2 = 20 (iterations)
        movz(0, 0, 0),       // 6: x0 = 0 (acc)
    ];
    // 7: LOOP（48× add + subs + b.ne = 50命令）
    for _ in 0..48 {
        prog.push(add_imm(0, 0, 1)); // add x0, x0, #1
    }
    prog.push(0xF100_0442); // subs x2, x2, #1
    prog.push(b_cond(0x1, 56, 7)); // b.ne LOOP
    prog.extend_from_slice(&HALT_TAIL);
    let handler: [u32; 5] = [
        0xD538_4020, // mrs x0, elr_el1
        0xF900_0020, // str x0, [x1]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];
    (prog, handler)
}

/// 第6段のテスト用マシン組み立て： GIC（PPI 27＝仮想タイマ）と
/// タイマ・DAIF をテスト側から直接設定する。ゲストのセットアップ
/// コードは VBAR だけを持つ（GIC の MMIO 設定をゲストに書かせない）。
fn timer_crossing_setup(
    machine: &mut Machine,
    core: &mut Arm64Core,
    prog: &[u32],
    handler: &[u32],
    cval: u64,
) {
    use goma_core::cpu::arm64::gic::{GicDistributor, GicRedistributor};
    load_words(machine, RAM_BASE, prog);
    load_words(machine, RAM_BASE + 0x2280, handler);
    let gic = core.gic_handle();
    machine
        .bus
        .map_device(0x0800_0000, 0x1_0000, Box::new(GicDistributor(gic.clone())));
    machine
        .bus
        .map_device(0x080A_0000, 0x2_0000, Box::new(GicRedistributor(gic.clone())));
    // GICD_CTLR: EnableGrp0 | EnableGrp1NS
    machine.bus.write(0x0800_0000, 4, 0b11).unwrap();
    // GICR IGROUPR0 / ISENABLER0: PPI 27 をグループ1・有効に
    machine.bus.write(0x080A_0000 + 0x1_0080, 4, 1u64 << 27).unwrap();
    machine.bus.write(0x080A_0000 + 0x1_0100, 4, 1u64 << 27).unwrap();
    {
        let mut g = gic.borrow_mut();
        g.icc_pmr = 0xFF;
        g.set_igrpen1(true);
    }
    core.daif = 0b1101; // I だけマスク解除
    core.sys.cntv_cval = cval;
    core.sys.cntv_ctl = 1; // 仮想タイマ有効
}

/// 第6段： タイマ割り込みの配送点がインタプリタと JIT で一致すること。
///
/// 満期は10周目の23命令目（全体で480命令目）に置く。ガードが無ければ
/// JIT は50命令ブロックを原子的に実行してしまい、割り込みは次の
/// ブロック境界（ループ先頭、満期より27命令遅い）で取られる。ガードが
/// あればブロックは辞退され、インタプリタが満期の命令ちょうどで割り
/// 込みを取る。両モードの ELR（＝割り込まれた命令のアドレス）と
/// cycles が一致すれば配送点が一致したことになる。
/// さらに JIT 統計 decline_timer が増えることで、ガードが実際に発火
/// したことも確認する（「成功したふり」をしない）。
#[test]
fn jit_stage6_timer_irq_delivery_matches_interpreter() {
    // セットアップ7命令＋ループ50命令×20回。満期は10周目の途中。
    // ループブロックは5周目入口で形成され（seen が4回目の訪問で
    // HOT_THRESHOLD に達する）、5〜9周目を JIT が実行してから、
    // 10周目入口でガードが辞退する。
    const SETUP_LEN: u64 = 7;
    const LOOP_LEN: u64 = 50;
    const CVAL: u64 = SETUP_LEN + 9 * LOOP_LEN + 23; // 480
    const LOOP_START: u64 = RAM_BASE + SETUP_LEN * 4;
    const EXPECT_ELR: u64 = LOOP_START + 23 * 4;

    let (prog, handler) = timer_crossing_program();

    // インタプリタ実行（基準）
    let (mut m1, mut c1) = core_with(&prog);
    timer_crossing_setup(&mut m1, &mut c1, &prog, &handler, CVAL);
    assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
    let elr_interp = read64(&mut m1, RESULT);
    let cycles_interp = c1.cycles;

    // JIT (Native) 実行
    let (mut m2, mut c2) = core_with(&prog);
    timer_crossing_setup(&mut m2, &mut c2, &prog, &handler, CVAL);
    c2.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m2, &mut c2), SliceOutcome::Halted);
    let elr_jit = read64(&mut m2, RESULT);
    let cycles_jit = c2.cycles;
    let st = c2.jit_stats().unwrap();

    assert_eq!(elr_interp, EXPECT_ELR, "インタプリタの配送点が想定と違う");
    assert_eq!(
        elr_jit, elr_interp,
        "JIT の割り込み配送点がインタプリタとずれている: jit={elr_jit:#x} interp={elr_interp:#x}"
    );
    assert_eq!(
        cycles_jit, cycles_interp,
        "配送までの cycles がずれている: jit={cycles_jit} interp={cycles_interp}"
    );
    assert_eq!(cycles_jit, CVAL + 5, "ハンドラ5命令分の cycles が合わない");
    assert!(
        st.insns_executed >= 50,
        "JIT がループブロックを一度も実行していない: {st:?}"
    );
    assert!(
        st.decline_timer >= 1,
        "タイマ満期の辞退が一度も発火していない（ガードが働いていない）: {st:?}"
    );
}

/// 第6段の残り穴： タイマ満期がブロック境界ちょうどに来る場合。
///
/// 2つの異なるブロック（A: 11命令、B: 12命令）を連鎖させ、満期を
/// ブロックAの先頭（＝前ブロックの末尾）に置く。`cycles_to_next_timer_at`
/// は満期済みを None（残り時間なし）として返すため、従来のガードは
/// 満期ちょうどのチェーン継続を素通りし、割り込みが遅れて取られた。
/// インタプリタは満期ちょうどで取る。両モードの ELR と cycles が
/// 一致すれば、チェーン越しの配送点も一致したことになる。
#[test]
fn jit_stage6_timer_irq_at_block_boundary_matches_interpreter() {
    // セットアップ7命令＋反復（A=11命令＋B=12命令）×20回。
    // 満期は9反復目のブロックA先頭（全体で191命令目）に置く。
    // ブロックA・Bは4反復目までに形成され、5反復目以降はチェーンで実行される。
    // （A末尾の b の飛び先と B の間に nop を1つ挟む： b の飛び先が
    // 直後の命令だと pc == insn_pc+4 となり jit_leader が立たず、
    // B が形成候補にならないため。nop は実行されない。）
    const SETUP_LEN: u64 = 7;
    const A_LEN: u64 = 11;
    const B_LEN: u64 = 12;
    const ITER_LEN: u64 = A_LEN + B_LEN; // 23
    const CVAL: u64 = SETUP_LEN + 8 * ITER_LEN; // 191
    const LOOP_A: u64 = RAM_BASE + SETUP_LEN * 4;

    let mut prog: Vec<u32> = vec![
        movz(1, 0x1000, 0),  // 0: x1 = 0x1000
        movk(1, 0x4000, 1),  // 1: x1 = RESULT (0x40001000)
        movz(10, 0x2000, 0), // 2: x10 = 0x2000
        movk(10, 0x4000, 1), // 3: x10 = VBAR (0x40002000)
        0xD518_C00A,         // 4: msr vbar_el1, x10
        movz(2, 20, 0),      // 5: x2 = 20 (iterations)
        movz(0, 0, 0),       // 6: x0 = 0 (acc)
    ];
    // 7: LOOP_A（add×10＋b LOOP_B）= 11命令
    for _ in 0..10 {
        prog.push(add_imm(0, 0, 1));
    }
    prog.push(b(17, 19));
    prog.push(0xD503_201F); // 18: nop（実行されない。B を非フォールスルーにするため）
    // 19: LOOP_B（add×10＋subs＋b.ne LOOP_A）= 12命令
    for _ in 0..10 {
        prog.push(add_imm(0, 0, 1));
    }
    prog.push(0xF100_0442); // subs x2, x2, #1
    prog.push(b_cond(0x1, 30, 7)); // b.ne LOOP_A
    prog.extend_from_slice(&HALT_TAIL);
    let handler: [u32; 5] = [
        0xD538_4020, // mrs x0, elr_el1
        0xF900_0020, // str x0, [x1]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];

    // インタプリタ実行（基準）
    let (mut m1, mut c1) = core_with(&prog);
    timer_crossing_setup(&mut m1, &mut c1, &prog, &handler, CVAL);
    assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
    let elr_interp = read64(&mut m1, RESULT);
    let cycles_interp = c1.cycles;

    // JIT (Native) 実行
    let (mut m2, mut c2) = core_with(&prog);
    timer_crossing_setup(&mut m2, &mut c2, &prog, &handler, CVAL);
    c2.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m2, &mut c2), SliceOutcome::Halted);
    let elr_jit = read64(&mut m2, RESULT);
    let cycles_jit = c2.cycles;
    let st = c2.jit_stats().unwrap();

    assert_eq!(elr_interp, LOOP_A, "インタプリタの配送点が想定と違う");
    assert_eq!(
        elr_jit, elr_interp,
        "JIT の割り込み配送点がインタプリタとずれている: jit={elr_jit:#x} interp={elr_interp:#x}"
    );
    assert_eq!(
        cycles_jit, cycles_interp,
        "配送までの cycles がずれている: jit={cycles_jit} interp={cycles_interp}"
    );
    assert_eq!(cycles_jit, CVAL + 5, "ハンドラ5命令分の cycles が合わない");
    assert!(
        st.insns_executed >= 50,
        "JIT がブロックを一度も実行していない: {st:?}"
    );
    assert!(
        st.decline_timer >= 1,
        "タイマ満期の辞退が一度も発火していない（ガードが働いていない）: {st:?}"
    );
}

/// 第6段： Host 連結でもタイマ満期をまたぐブロックは返さないこと。
/// タイマを武装せずにループを走らせてブロックを形成させ、コンパイルを
/// 登録してから満期を現在時刻の23命令先（ブロック長50より短い）に置く。
/// このとき連結照会は None を返すこと。満期を100命令先に置き直すと
/// Some(id) に戻ること（ガードが「またがない」場合は通す）。
#[test]
fn jit_stage6_host_chain_lookup_skips_timer_crossing_block() {
    let (prog, handler) = timer_crossing_program();
    let (mut m, mut c) = core_with(&prog);
    // タイマ無しで走らせる（cntv_ctl=0 のまま。満期が無いので
    // ガードは発火せず、ループは20周して HALT_TAIL で停止する）。
    load_words(&mut m, RAM_BASE, &prog);
    load_words(&mut m, RAM_BASE + 0x2280, &handler);
    c.jit_enable(JitMode::Host);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    let st = c.jit_stats().unwrap();
    assert!(st.formed >= 1, "ループブロックが形成されていない: {st:?}");
    assert_eq!(
        st.decline_timer, 0,
        "タイマ無しのはずが辞退が発火している: {st:?}"
    );
    // コンパイルを登録して host_ready を立てる。
    let mut registered = Vec::new();
    while let Some((id, _)) = c.jit_pending() {
        c.jit_host_register(id, true);
        registered.push(id);
    }
    assert!(!registered.is_empty(), "形成済みブロックが pending に無い");

    let loop_pc = RAM_BASE + 7 * 4;
    // 満期を現在 cycles の23命令先に置く（ブロック長50より短い）。
    c.sys.cntv_cval = c.cycles + 23;
    c.sys.cntv_ctl = 1;
    assert_eq!(
        c.jit_chain_lookup(loop_pc, 100_000),
        None,
        "タイマ満期をまたぐブロックが連結照会から返った"
    );
    // 満期を100命令先に置き直す（ブロック長50より長い）と通る。
    // ただし自己ループブロックは予算いっぱいまで回るため、照会時の
    // 予算も100に絞る（最大実行数 floor(100/50)*50 = 100 が満期と
    // ちょうど一致し、またがない）。予算100_000のままでは最大実行数
    // が100_000になり、やはり None が正しい。
    c.sys.cntv_cval = c.cycles + 100;
    assert!(
        c.jit_chain_lookup(loop_pc, 100).is_some(),
        "タイマ満期をまたがないのにブロックが返ってこない"
    );
    assert_eq!(
        c.jit_chain_lookup(loop_pc, 100_000),
        None,
        "自己ループの最大実行数が満期を超えるのにブロックが返った"
    );
}

/// 第6段（続き）： DAIFでマスクされた保留中の割り込みの配送点が
/// インタプリタと JIT で一致すること。
///
/// 仕組み： Aループ（daifclr→ADD群→daifset）とBループ（ADD群のみ）を
/// 交互に回す。タイマ満期は2周目のBループの途中に置く。Bにはマスク
/// 解除が無いため、満期を過ぎても割り込みは保留されたままBを抜け、
/// 3周目のAループ先頭で初めて解除可能になる。ガードが無ければ JIT は
/// Aのブロック（daifclrを含む）を原子的に実行してしまい、割り込みは
/// Aの末尾（次の命令）で取られる。ガードがあれば A のブロックは辞退
/// され、インタプリタが daifclr の直後で割り込みを取る。両モードの
/// ELR が一致すれば配送点が一致したことになる。decline_irq_masked が
/// 増えることで、ガードが実際に発火したことも確認する。
#[test]
fn jit_stage6_masked_irq_delivery_matches_interpreter() {
    // セットアップ7命令＋外周（A 500＋B 500＋外周2命令）。満期は
    // 2周目のBループの23命令目。3周目のAループ先頭で割り込みを取る。
    const SETUP_LEN: u64 = 7;
    const CVAL: u64 = SETUP_LEN + 1004 + 1 + 500 + 1 + 23; // 1536
    const A_HEAD: u64 = RAM_BASE + 8 * 4;
    const EXPECT_ELR: u64 = A_HEAD + 4; // daifclr の直後の ADD

    // Aループ: daifclr, 46×add, daifset, subs, b.ne（50命令）
    // Bループ: 48×add, subs, b.ne（50命令）
    let mut prog: Vec<u32> = vec![
        movz(1, 0x1000, 0),  // 0: x1 = 0x1000
        movk(1, 0x4000, 1),  // 1: x1 = RESULT (0x40001000)
        movz(10, 0x2000, 0), // 2: x10 = 0x2000
        movk(10, 0x4000, 1), // 3: x10 = VBAR (0x40002000)
        0xD518_C00A,         // 4: msr vbar_el1, x10
        movz(5, 3, 0),       // 5: x5 = 3 (rounds; 3周目で割り込みを取る)
        movz(0, 0, 0),       // 6: x0 = 0 (acc)
        movz(2, 10, 0),      // 7: OUTER: x2 = 10
        0xD503_42FF,         // 8: A_LOOP: msr daifclr, #2
    ];
    for _ in 0..46 {
        prog.push(add_imm(0, 0, 1)); // 9..54: add x0, x0, #1
    }
    prog.push(0xD503_42DF); // 55: msr daifset, #2
    prog.push(0xF100_0442); // 56: subs x2, x2, #1
    prog.push(b_cond(0x1, 57, 8)); // 57: b.ne A_LOOP
    prog.push(movz(3, 10, 0)); // 58: x3 = 10
    for _ in 0..48 {
        prog.push(add_imm(0, 0, 1)); // 59..106: B_LOOP: add x0, x0, #1
    }
    prog.push(0xF100_0463); // 107: subs x3, x3, #1
    prog.push(b_cond(0x1, 108, 59)); // 108: b.ne B_LOOP
    prog.push(0xF100_04A5); // 109: subs x5, x5, #1
    prog.push(b_cond(0x1, 110, 7)); // 110: b.ne OUTER
    prog.extend_from_slice(&HALT_TAIL);

    let handler: [u32; 5] = [
        0xD538_4020, // mrs x0, elr_el1
        0xF900_0020, // str x0, [x1]
        HALT_TAIL[0],
        HALT_TAIL[1],
        HALT_TAIL[2],
    ];

    // インタプリタ実行（基準）。DAIFは最初からマスクしたままにする
    // （timer_crossing_setup は I を解除するため、上書きする）。
    let (mut m1, mut c1) = core_with(&prog);
    timer_crossing_setup(&mut m1, &mut c1, &prog, &handler, CVAL);
    c1.daif = 0b1111;
    assert_eq!(run_to_halt(&mut m1, &mut c1), SliceOutcome::Halted);
    let elr_interp = read64(&mut m1, RESULT);
    let cycles_interp = c1.cycles;

    // JIT (Native) 実行
    let (mut m2, mut c2) = core_with(&prog);
    timer_crossing_setup(&mut m2, &mut c2, &prog, &handler, CVAL);
    c2.daif = 0b1111;
    c2.jit_enable(JitMode::Native);
    assert_eq!(run_to_halt(&mut m2, &mut c2), SliceOutcome::Halted);
    let elr_jit = read64(&mut m2, RESULT);
    let cycles_jit = c2.cycles;
    let st = c2.jit_stats().unwrap();

    assert_eq!(elr_interp, EXPECT_ELR, "インタプリタの配送点が想定と違う");
    assert_eq!(
        elr_jit, elr_interp,
        "JIT の割り込み配送点がインタプリタとずれている: jit={elr_jit:#x} interp={elr_interp:#x}"
    );
    assert_eq!(
        cycles_jit, cycles_interp,
        "配送までの cycles がずれている: jit={cycles_jit} interp={cycles_interp}"
    );
    assert_eq!(cycles_jit, 2022, "ハンドラまでの cycles が合わない");
    assert!(
        st.insns_executed >= 500,
        "JIT がループブロックを一度も実行していない: {st:?}"
    );
    assert!(
        st.decline_irq_masked >= 1,
        "保留マスク割り込みの辞退が一度も発火していない（ガードが働いていない）: {st:?}"
    );
}

// ---------- 第6段の残り穴： IC IVAU の無効化（2026-12-08 の実ブート分岐の真因） ----------

/// 第6段の残り穴： IC IVAU を JIT ブロック内で no-op 化すると、ジャンプ
/// ラベルのパッチが JIT に見えなくなる。
///
/// 実ブート（2026-12-08 の diffboot 二分探索で窓 (86.41M, 86.412M] に
/// 絞った）では、`dynamic_might_resched` 先頭の NOP サイトが
/// `static_key_enable(sk_dynamic_preempt_schedule)` で `b` へパッチ
/// された後も、JIT は古い NOP を含むブロックを実行し続け、インタプリタ
/// と 3 命令の位相ずれを起こした。パッチの書き込みは fixmap 別名 VA
/// 経由のため `jit_note_store` の VA ページ判定をすり抜け、唯一の通知
/// である IC IVAU が `system_form` で `SysForm::Nop` になっていたため、
/// 無効化が完全に失われていた。真因はエンコードの見落とし：実ブートの
/// `ic ivau` は op1=3（0xd50b7523）で、op1=0 前提の判定では Nop 化
/// され、インタプリタ側の exec_sys でも op1=3 の IC は DC の no-op に
/// 落ちていた。テストの命令語も 0xD50B_7534（op1=3）を使うこと。
///
/// テスト： 小関数 f（先頭 NOP → add #1 → ret）をループから 16 回呼ぶ。
/// 8 回呼んだところでテスト側が RAM を直接書き換え、f 先頭の NOP を
/// `b alt`（alt： add #100 → ret）に変える（ゲストのストア経路だと
/// jit_note_store が先に落としてしまうため直接書き換え＝fixmap 別名
/// ストアの再現）。ゲストは毎反復 `ic ivau, x20` を実行する。IC が
/// 正しく無効化すれば、書き換え後の呼び出しは alt を通り acc は
/// 8*1 + 8*100 = 808 になる（スライス境界のずれで多少前後するため
/// 範囲で判定）。無効化が壊れていれば古いブロックが実行され続け、
/// acc は 16 のままになる。
#[test]
fn jit_stage6_ic_ivau_invalidates_block() {
    fn bl(from: i32, to: i32) -> u32 {
        0x9400_0000 | (((to - from) as u64 & 0x3FF_FFFF) as u32)
    }
    const IC_IVAU_X20: u32 = 0xD50B_7534; // ic ivau, x20（op1=3, crn=7, crm=5, op2=1）
    const NOP: u32 = 0xD503_201F;
    const RET: u32 = 0xD65F_03C0;
    const B_ALT: u32 = 0x1400_0003; // b +3命令（idx17 → idx20）
    let prog: &[u32] = &[
        movz(0, 0, 0),           // 0: acc = 0
        movz(19, 0, 0),          // 1: i = 0
        movz(20, 0x4000, 1),     // 2: x20 = RAM_BASE
        add_imm(20, 20, 68),     // 3: x20 = &f (idx17)
        movz(21, 0x4000, 1),     // 4: x21 = RAM_BASE
        0x9140_06B5,             // 5: add x21, x21, #1, lsl #12 (= RESULT)
        IC_IVAU_X20,             // 6: loop: ic ivau, x20
        bl(7, 17),               // 7: bl f
        add_imm(19, 19, 1),      // 8: i += 1
        str64(19, 21, 0),        // 9: RESULT = i（呼び出し回数。テストがポーリング）
        subs_imm(19, 16),        // 10: cmp i, #16
        b_cond(0xB, 11, 6),      // 11: b.lt loop
        movz(3, 0x4000, 1),      // 12: x3 = RAM_BASE
        str64(0, 3, 0x1000),     // 13: RESULT = acc
        HALT_TAIL[0],            // 14
        HALT_TAIL[1],            // 15
        HALT_TAIL[2],            // 16
        NOP,                     // 17: f: ジャンプラベル・サイト
        add_imm(0, 0, 1),        // 18: acc += 1
        RET,                     // 19: ret
        add_imm(0, 0, 100),      // 20: alt: acc += 100
        RET,                     // 21: ret
    ];
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Native);
    // 8回呼んだところでパッチする（f のブロックが形成された後であること）。
    // RESULT（呼び出し回数）をスライスごとにポーリングする。
    let mut patched = false;
    let mut outcome = SliceOutcome::SliceExhausted;
    for _ in 0..100 {
        let (o, _) = c.run_slice(&mut m.bus, 64).unwrap();
        outcome = o;
        if o != SliceOutcome::SliceExhausted {
            break;
        }
        let done = read64(&mut m, RESULT);
        if !patched && done >= 8 && done < 16 {
            // f 先頭の NOP を `b alt` に直接書き換える（fixmap 別名ストアの再現）。
            load_words(&mut m, RAM_BASE + 17 * 4, &[B_ALT]);
            patched = true;
        }
    }
    assert!(patched, "パッチする前にゲストが終わった");
    assert_eq!(outcome, SliceOutcome::Halted, "ゲストが halt しなかった");
    let acc = read64(&mut m, RESULT);
    // 書き換え前は acc+=1、書き換え後は acc+=100。パッチ時点のずれで
    // 115〜808 の範囲になる。16 ちょうどなら古いブロックが実行された。
    assert!(
        acc > 100 && acc <= 808,
        "IC IVAU で無効化されず古いブロックが実行された: acc={acc}"
    );
    let st = c.jit_stats().unwrap();
    assert!(
        st.tlbi_precise_dropped >= 1,
        "IC IVAU でブロックが一度も落ちていない: {st:?}"
    );
    assert!(
        st.insns_executed > 0,
        "JIT が一度も実行していない: {st:?}"
    );
}

/// 第6段の続き（2026-12-10 measure-jit で発見）： Host モードで
/// 未コンパイル（pending 中）のブロックが IC IVAU で落とされると、
/// その id が pending 先頭に残り、`jit_pending` が None を返し続けて
/// キュー全体が永久に詰まる。以後に形成されたブロックは一切
/// コンパイルされず、カバレッジが 86.7%（第5段）→47.7% に落ちた
/// （decline_not_ready 3.18M→51.3M、host_compiles 32,099→24,053）。
/// 落としたブロックが再形成されれば同じ id で復活して詰まりは解けるが、
/// 一度きりのコードでは解けない。落下経路で pending も掃除すること。
#[test]
fn jit_stage6_host_pending_survives_ic_drop_of_uncompiled_block() {
    // ループA（idx3）→ ic ivau 自ページ → ループB（idx13、別PC）→ halt。
    // ホスト側コンパイルは一切サービスしないため、A・B とも未準備のまま
    // pending に積まれる。IC で A が落ちた後、B が取り出せることが要件。
    let prog: &[u32] = &[
        movz(19, 0, 0),       // 0: i = 0
        movz(0, 0, 0),        // 1: acc = 0
        movz(22, 0x4000, 1),  // 2: x22 = RAM_BASE
        add_imm(0, 0, 1),     // 3: LOOP_A: acc += 1
        add_imm(19, 19, 1),   // 4: i += 1
        subs_imm(19, 20),     // 5: cmp i, #20
        b_cond(0xB, 6, 3),    // 6: b.lt LOOP_A
        0xD50B_7536,          // 7: ic ivau, x22（op1=3、自ページのブロックを落とす）
        movz(19, 0, 0),       // 8: i = 0
        b(9, 11),             // 9: b LOOP_B へ（間に nop を挟みリーダにする）
        0xD503_201F,          // 10: nop
        add_imm(0, 0, 2),     // 11: LOOP_B: acc += 2
        add_imm(19, 19, 1),   // 12: i += 1
        subs_imm(19, 20),     // 13: cmp i, #20
        b_cond(0xB, 14, 11),  // 14: b.lt LOOP_B
        movz(3, 0x4000, 1),   // 15: x3 = RAM_BASE
        str64(0, 3, 0x1000),  // 16: RESULT = acc
        HALT_TAIL[0],         // 17
        HALT_TAIL[1],         // 18
        HALT_TAIL[2],         // 19
    ];
    let (mut m, mut c) = core_with(prog);
    c.jit_enable(JitMode::Host);
    assert_eq!(run_to_halt(&mut m, &mut c), SliceOutcome::Halted);
    assert_eq!(read64(&mut m, RESULT), 60);
    let st = c.jit_stats().unwrap();
    assert!(
        st.tlbi_precise_dropped >= 1,
        "IC IVAU でブロックが落ちていない（テスト前提が崩れている）: {st:?}"
    );
    // pending を全て登録できること（先頭の死んだ id で詰まらないこと）
    let mut registered = Vec::new();
    while let Some((id, _)) = c.jit_pending() {
        c.jit_host_register(id, true);
        registered.push(id);
    }
    assert!(
        !registered.is_empty(),
        "pending キューが死んだ id で詰まっている（登録できたブロックが無い）"
    );
    let loop_b_pc = RAM_BASE + 11 * 4;
    let id = c.jit_chain_lookup(loop_b_pc, 100_000).expect(
        "IC 落下後に形成されたブロックBが未準備のまま（pending 詰まり）",
    );
    assert!(registered.contains(&id));
}
