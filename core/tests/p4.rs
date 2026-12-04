//! P4検証テスト（設計書 §10 P4 / §9 テストの規律）。
//!
//! 対象： x86_64ロングモード実行系、4レベルページング、IDT例外配送、
//! I/Oポート空間（16550 UART のポート接続）。
//! ゲストプログラムは `p4_programs/*.s` を GNU as で組み立てたもので、
//! 生成物 `*.bin` を `include_bytes!` で取り込む。
//! 再生成: `cd p4_programs && as --64 -o X.o X.s && ld -T link.ld
//! -Ttext=0x10000 -o X.elf X.o && objcopy -O binary X.elf X.bin`
//! （ハンドラ類は -Ttext=0x11000）。

use goma_core::cpu::x86_64::X86_64Core;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::error::GomaError;
use goma_core::machine::Machine;

const RAM_SIZE: usize = 16 * 1024 * 1024;
const CODE_BASE: u64 = 0x10000;
const HANDLER_BASE: u64 = 0x11000;
const PML4: u64 = 0x1000;
const PDPT: u64 = 0x2000;
const PD: u64 = 0x3000;
const PT: u64 = 0x5000;
const IDT_BASE: u64 = 0x4000;
const STACK_TOP: u64 = 0x80000;
const COM1: u16 = 0x3F8;
/// インラインテスト用のスクラッチ領域（ページテーブル・IDTと重ならない）。
const SCRATCH: u64 = 0x6000;

const HELLO: &[u8] = include_bytes!("p4_programs/hello.bin");
const FAULT: &[u8] = include_bytes!("p4_programs/fault.bin");
const UD: &[u8] = include_bytes!("p4_programs/ud.bin");
const PFRO: &[u8] = include_bytes!("p4_programs/pfro.bin");
const NX: &[u8] = include_bytes!("p4_programs/nx.bin");
const HANDLER_PF: &[u8] = include_bytes!("p4_programs/handler_pf.bin");
const HANDLER_UD: &[u8] = include_bytes!("p4_programs/handler_ud.bin");
const HANDLER_PFRO: &[u8] = include_bytes!("p4_programs/handler_pfro.bin");
const HANDLER_NX: &[u8] = include_bytes!("p4_programs/handler_nx.bin");
const HANDLER_DE: &[u8] = include_bytes!("p4_programs/handler_de.bin");

/// x86 PC（RAM 0始まり、COM1 をポート接続）のエンジンを作る。
fn build_pc() -> Engine {
    let mut machine = Machine::new(0, RAM_SIZE, 16);
    machine.attach_port_uart(COM1, 4);
    let core = X86_64Core::new();
    Engine::new(machine, Box::new(core))
}

fn ram_write(engine: &mut Engine, addr: u64, size: u8, value: u64) {
    engine.machine.bus.ram_mut().write(addr, size, value).unwrap();
}

fn ram_read(engine: &Engine, addr: u64, size: u8) -> u64 {
    engine.machine.bus.ram().read(addr, size).unwrap()
}

fn load(engine: &mut Engine, addr: u64, bytes: &[u8]) {
    engine
        .machine
        .bus
        .ram_mut()
        .load_image(addr, bytes)
        .unwrap();
}

fn core_of(engine: &mut Engine) -> &mut X86_64Core {
    engine
        .core
        .as_any()
        .downcast_mut::<X86_64Core>()
        .unwrap()
}

/// 恒等マッピングのページテーブルを構築する。
/// `special` が Some((page, flags)) の場合、その4KBページだけ
/// PT経由で指定フラグでマップする（読み取り専用・NXテスト用）。
fn setup_paging(engine: &mut Engine, special: Option<(u64, u64)>) {
    ram_write(engine, PML4, 8, PDPT | 0x3);
    ram_write(engine, PDPT, 8, PD | 0x3);
    match special {
        None => {
            for i in 0..8u64 {
                ram_write(engine, PD + i * 8, 8, (i * 0x200000) | 0x83);
            }
        }
        Some((page, flags)) => {
            ram_write(engine, PD, 8, PT | 0x3);
            for i in 1..8u64 {
                ram_write(engine, PD + i * 8, 8, (i * 0x200000) | 0x83);
            }
            for i in 0..512u64 {
                let addr = i * 0x1000;
                let entry = if addr == page { addr | flags } else { addr | 0x3 };
                ram_write(engine, PT + i * 8, 8, entry);
            }
        }
    }
}

/// IDTに割り込みゲート（セレクタ 0x08、DPL 0、P=1、タイプ 0xE）を1本書く。
fn install_gate(engine: &mut Engine, vector: u8, handler_va: u64) {
    let base = IDT_BASE + vector as u64 * 16;
    let lo = (handler_va & 0xffff)
        | (0x08u64 << 16)
        | (0x8Eu64 << 40)
        | ((handler_va >> 16 & 0xffff) << 48);
    let hi = handler_va >> 32;
    ram_write(engine, base, 8, lo);
    ram_write(engine, base + 8, 8, hi);
}

/// ロングモードへ遷移し、コード先頭から実行を開始する。
fn enter_long_mode(engine: &mut Engine, code_va: u64) {
    engine.reset(code_va).unwrap();
    let core = core_of(engine);
    core.enter_long_mode(PML4, IDT_BASE, 256 * 16 - 1);
    core.regs[4] = STACK_TOP; // RSP
}

/// インラインプログラムを標準設定で実行する（停止まで）。
fn run_inline(code: &[u8]) -> (Engine, SliceOutcome) {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, code);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    (engine, outcome)
}

#[test]
fn long_mode_required() {
    // ロングモードへ遷移させなければ run_slice は明示的に失敗する。
    let mut engine = build_pc();
    engine.reset(CODE_BASE).unwrap();
    let r = engine.run_slice(10);
    assert!(matches!(r, Err(GomaError::Unimplemented(_))));
}

#[test]
fn hello_runs_and_prints() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, HELLO);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"X86_64 ALIVE\nOK\n");
    assert_eq!(ram_read(&engine, 0x20000, 8), 42);
    assert_eq!(core_of(&mut engine).regs[1], 42); // RCX = 42（pop の結果）
}

#[test]
fn page_fault_delivered_to_handler() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, FAULT);
    load(&mut engine, HANDLER_BASE, HANDLER_PF);
    setup_paging(&mut engine, None);
    install_gate(&mut engine, 14, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"BEFORE\nPF\n");
    // CR2 はフォルトした仮想アドレス、スタック先頭はエラーコード 0x0。
    assert_eq!(core_of(&mut engine).cr2, 0x1_0000_0000);
    let rsp = core_of(&mut engine).regs[4];
    assert_eq!(ram_read(&engine, rsp, 8), 0x0);
}

#[test]
fn ud_delivered_to_handler() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, UD);
    load(&mut engine, HANDLER_BASE, HANDLER_UD);
    setup_paging(&mut engine, None);
    install_gate(&mut engine, 6, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"BEFORE\nUD\n");
    // #UD はエラーコードを積まない（プッシュは5個＝40バイト）。
    assert_eq!(core_of(&mut engine).regs[4], STACK_TOP - 40);
}

#[test]
fn page_fault_write_to_readonly_page() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, PFRO);
    load(&mut engine, HANDLER_BASE, HANDLER_PFRO);
    setup_paging(&mut engine, Some((0x20000, 0x1))); // P のみ（読み取り専用）
    install_gate(&mut engine, 14, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"BEFORE\nPFRO\n");
    assert_eq!(core_of(&mut engine).cr2, 0x20000);
    let rsp = core_of(&mut engine).regs[4];
    assert_eq!(ram_read(&engine, rsp, 8), 0x3); // P=1, W=1
}

#[test]
fn page_fault_nx_fetch() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, NX);
    load(&mut engine, HANDLER_BASE, HANDLER_NX);
    setup_paging(&mut engine, Some((0x30000, 0x3 | (1u64 << 63)))); // P|W|NX
    install_gate(&mut engine, 14, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"BEFORE\nPFNX\n");
    assert_eq!(core_of(&mut engine).cr2, 0x30000);
    let rsp = core_of(&mut engine).regs[4];
    assert_eq!(ram_read(&engine, rsp, 8), 0x11); // P=1, I/D=1
}

#[test]
fn cpuid_leaf0() {
    // mov eax,0; cpuid; 結果を [SCRATCH] へ格納して hlt。
    let code: &[u8] = &[
        0xB8, 0x00, 0x00, 0x00, 0x00, // mov eax, 0
        0x0F, 0xA2, // cpuid
        0x49, 0xB8, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov r8, 0x6000
        0x41, 0x89, 0x00, // mov [r8], eax
        0x41, 0x89, 0x58, 0x08, // mov [r8+8], ebx
        0x41, 0x89, 0x48, 0x10, // mov [r8+16], ecx
        0x41, 0x89, 0x50, 0x18, // mov [r8+24], edx
        0xF4, // hlt
    ];
    let (engine, outcome) = run_inline(code);
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(ram_read(&engine, SCRATCH, 4), 1); // 最大基本リーフ
    assert_eq!(ram_read(&engine, SCRATCH + 8, 4) as u32, u32::from_le_bytes(*b"Goma"));
    assert_eq!(ram_read(&engine, SCRATCH + 16, 4) as u32, u32::from_le_bytes(*b"86  "));
    assert_eq!(ram_read(&engine, SCRATCH + 24, 4) as u32, u32::from_le_bytes(*b"OS x"));
}

#[test]
fn cpuid_leaf1_and_extended() {
    let code: &[u8] = &[
        0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
        0x0F, 0xA2, // cpuid
        0x49, 0xB8, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov r8, 0x6000
        0x41, 0x89, 0x10, // mov [r8], edx
        0x41, 0x89, 0x48, 0x08, // mov [r8+8], ecx
        0xB8, 0x00, 0x00, 0x00, 0x80, // mov eax, 0x80000000
        0x0F, 0xA2, // cpuid
        0x41, 0x89, 0x40, 0x10, // mov [r8+16], eax
        0xB8, 0x01, 0x00, 0x00, 0x80, // mov eax, 0x80000001
        0x0F, 0xA2, // cpuid
        0x41, 0x89, 0x50, 0x18, // mov [r8+24], edx
        0xF4, // hlt
    ];
    let (engine, outcome) = run_inline(code);
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    let edx1 = ram_read(&engine, SCRATCH, 4);
    assert_ne!(edx1 & (1 << 15), 0, "CMOV を報告すること");
    assert_eq!(edx1 & (1 << 25), 0, "未実装の SSE を報告してはならない");
    assert_eq!(ram_read(&engine, SCRATCH + 8, 4), 0);
    assert_eq!(ram_read(&engine, SCRATCH + 16, 4), 0x8000_0001);
    let edx_ext = ram_read(&engine, SCRATCH + 24, 4);
    assert_ne!(edx_ext & (1 << 29), 0, "Long mode ビット");
    assert_ne!(edx_ext & (1 << 26), 0, "1GBページビット");
    assert_ne!(edx_ext & (1 << 20), 0, "NX ビット");
}

#[test]
fn mov_cr_and_msr_roundtrip() {
    let code: &[u8] = &[
        0x48, 0xB8, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov rax, 0x1000
        0x0F, 0x22, 0xD8, // mov cr3, rax
        0x0F, 0x20, 0xD9, // mov rcx, cr3
        0x49, 0xB8, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov r8, 0x6000
        0x49, 0x89, 0x08, // mov [r8], rcx
        0xB9, 0x80, 0x00, 0x00, 0xC0, // mov ecx, 0xC0000080 (EFER)
        0x0F, 0x32, // rdmsr
        0x41, 0x89, 0x40, 0x08, // mov [r8+8], eax
        0x41, 0x89, 0x50, 0x10, // mov [r8+16], edx
        0xB9, 0x00, 0x01, 0x00, 0xC0, // mov ecx, 0xC0000100 (FS_BASE)
        0xB8, 0x34, 0x12, 0x00, 0x00, // mov eax, 0x1234
        0xBA, 0x00, 0x00, 0x00, 0x00, // mov edx, 0
        0x0F, 0x30, // wrmsr
        0x0F, 0x32, // rdmsr
        0x41, 0x89, 0x40, 0x18, // mov [r8+24], eax
        0xF4, // hlt
    ];
    let (engine, outcome) = run_inline(code);
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(ram_read(&engine, SCRATCH, 8), 0x1000);
    assert_eq!(ram_read(&engine, SCRATCH + 8, 4), 0xD00); // EFER = LME|LMA|NXE
    assert_eq!(ram_read(&engine, SCRATCH + 16, 4), 0);
    assert_eq!(ram_read(&engine, SCRATCH + 24, 4), 0x1234); // FS_BASE
}

#[test]
fn rdtsc_is_unimplemented() {
    // RDTSC は未実装として明示的に失敗する（成功したふりをしない、§9）。
    let code: &[u8] = &[0x0F, 0x31, 0xF4];
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, code);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    let r = engine.run_slice(10);
    assert!(matches!(r, Err(GomaError::Unimplemented(_))));
}

#[test]
fn invalid_opcode_delivers_ud() {
    // 0x06（PUSH ES）は64ビットモードで無効 → #UD として配送される。
    let code: &[u8] = &[0x06, 0xF4];
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, code);
    load(&mut engine, HANDLER_BASE, HANDLER_UD);
    setup_paging(&mut engine, None);
    install_gate(&mut engine, 6, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"UD\n");
}

#[test]
fn uart_port_registers() {
    // 16550 の LCR/DLAB/分周ラッチ/LSR/スクラッチを IN/OUT で往復する。
    // COM1 は 0x3F8–0x3FF のため、imm8 形式（0x00–0xFF）ではなく
    // DX 経由の IN/OUT を使う。
    let code: &[u8] = &[
        0x66, 0xBA, 0xFB, 0x03, 0xB0, 0x80, 0xEE, // mov dx,0x3FB; mov al,0x80; out dx,al (LCR=DLAB)
        0x66, 0xBA, 0xF8, 0x03, 0xB0, 0x01, 0xEE, // mov dx,0x3F8; mov al,1; out dx,al (DLL=1)
        0x66, 0xBA, 0xF9, 0x03, 0xB0, 0x00, 0xEE, // mov dx,0x3F9; mov al,0; out dx,al (DLM=0)
        0x66, 0xBA, 0xFB, 0x03, 0xB0, 0x03, 0xEE, // mov dx,0x3FB; mov al,3; out dx,al (LCR=8N1)
        0x66, 0xBA, 0xFB, 0x03, 0xB0, 0x80, 0xEE, // mov dx,0x3FB; mov al,0x80; out dx,al (LCR=DLAB)
        0x66, 0xBA, 0xF8, 0x03, 0xEC, // mov dx,0x3F8; in al,dx (DLL)
        0x49, 0xB8, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov r8,0x6000
        0x41, 0x88, 0x00, // mov [r8],al
        0x66, 0xBA, 0xF9, 0x03, 0xEC, // mov dx,0x3F9; in al,dx (DLM)
        0x41, 0x88, 0x40, 0x01, // mov [r8+1],al
        0x66, 0xBA, 0xFD, 0x03, 0xEC, // mov dx,0x3FD; in al,dx (LSR)
        0x41, 0x88, 0x40, 0x02, // mov [r8+2],al
        0x66, 0xBA, 0xFF, 0x03, 0xB0, 0x5A, 0xEE, // mov dx,0x3FF; mov al,0x5A; out dx,al (SCR)
        0xEC, // in al,dx (SCR)
        0x41, 0x88, 0x40, 0x03, // mov [r8+3],al
        0xF4, // hlt
    ];
    let (engine, outcome) = run_inline(code);
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(ram_read(&engine, SCRATCH, 1), 1); // DLL
    assert_eq!(ram_read(&engine, SCRATCH + 1, 1), 0); // DLM
    assert_eq!(ram_read(&engine, SCRATCH + 2, 1), 0x60); // LSR
    assert_eq!(ram_read(&engine, SCRATCH + 3, 1), 0x5A); // SCR
}

#[test]
fn snapshot_deterministic_replay() {
    // 途中スナップショット→復元→続行が、通し実行と一致すること（§4.3/§4.4）。
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, HELLO);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    let _ = engine.run_slice(5).unwrap();
    let snap = engine.snapshot();
    engine.output.clear();
    let outcome1 = engine.run_until_stop(100_000).unwrap();
    let output1 = engine.output.clone();
    engine.restore(&snap).unwrap();
    engine.output.clear();
    let outcome2 = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome1, outcome2);
    assert_eq!(output1, engine.output);
    assert_eq!(engine.output, b"X86_64 ALIVE\nOK\n");
}

#[test]
fn lgdt_lidt_sgdt_sidt_roundtrip() {
    let code: &[u8] = &[
        0x49, 0xB8, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov r8, 0x6000
        0x49, 0x0F, 0x01, 0x08, // sidt [r8]
        0x66, 0x49, 0xC7, 0x40, 0x10, 0xFF, 0xFF, // mov word [r8+16], 0xFFFF
        0x49, 0xC7, 0x40, 0x12, 0x00, 0x50, 0x00, 0x00, // mov qword [r8+18], 0x5000
        0x49, 0x0F, 0x01, 0x50, 0x10, // lgdt [r8+16]
        0x49, 0x0F, 0x01, 0x40, 0x20, // sgdt [r8+32]
        0xF4, // hlt
    ];
    let (mut engine, outcome) = run_inline(code);
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(ram_read(&engine, SCRATCH, 2), 0xFFF); // IDT limit
    assert_eq!(ram_read(&engine, SCRATCH + 2, 8), IDT_BASE); // IDT base
    assert_eq!(ram_read(&engine, SCRATCH + 32, 2), 0xFFFF); // GDT limit
    assert_eq!(ram_read(&engine, SCRATCH + 34, 8), 0x5000); // GDT base
    assert_eq!(core_of(&mut engine).gdtr_base, 0x5000);
}

#[test]
fn rep_movsb_copies_memory() {
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, &[
        0x48, 0xBE, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov rsi, 0x6000
        0x48, 0xBF, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov rdi, 0x7000
        0xB9, 0x05, 0x00, 0x00, 0x00, // mov ecx, 5
        0xF3, 0xA4, // rep movsb
        0xF4, // hlt
    ]);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    // コピー元に "HELLO" を置く。
    engine
        .machine
        .bus
        .ram_mut()
        .load_image(0x6000, b"HELLO")
        .unwrap();
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    let mut buf = [0u8; 5];
    engine
        .machine
        .bus
        .ram()
        .read_bytes(0x7000, &mut buf)
        .unwrap();
    assert_eq!(&buf, b"HELLO");
    assert_eq!(core_of(&mut engine).regs[1], 0); // RCX = 0
}

#[test]
fn div_by_zero_delivers_de() {
    // 0除算 → #DE（ベクタ0）としてハンドラへ配送される。
    let code: &[u8] = &[
        0x31, 0xC0, // xor eax, eax
        0x31, 0xDB, // xor ebx, ebx
        0xF7, 0xF3, // div ebx
        0xF4, // hlt
    ];
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, code);
    load(&mut engine, HANDLER_BASE, HANDLER_DE);
    setup_paging(&mut engine, None);
    install_gate(&mut engine, 0, HANDLER_BASE);
    enter_long_mode(&mut engine, CODE_BASE);
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    assert_eq!(engine.output, b"DE\n");
}

#[test]
fn double_fault_without_idt() {
    // IDTゲート未設定で例外が起きると、二重フォルトとして明示的に止まる。
    let code: &[u8] = &[
        0x31, 0xC0, // xor eax, eax
        0x31, 0xDB, // xor ebx, ebx
        0xF7, 0xF3, // div ebx → #DE
        0xF4, // hlt
    ];
    let mut engine = build_pc();
    load(&mut engine, CODE_BASE, code);
    setup_paging(&mut engine, None);
    enter_long_mode(&mut engine, CODE_BASE);
    let r = engine.run_until_stop(100_000);
    match r {
        Err(GomaError::Fault(msg)) => assert!(msg.contains("二重フォルト"), "{msg}"),
        other => panic!("二重フォルトが期待されるが、結果は {other:?}"),
    }
}
