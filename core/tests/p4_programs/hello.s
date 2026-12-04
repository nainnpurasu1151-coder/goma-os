// x86_64 ロングモードのテスト用ゲストプログラム。
// 組み立て: as --64 -o hello.o hello.s && objcopy -O binary hello.o hello.bin
// ロード先: 仮想アドレス 0x10000（恒等マッピング）。COM1 (0x3F8) へ出力する。
// 期待する出力: "X86_64 ALIVE\nOK\n"、かつ [0x20000] に 42 が格納されること。

    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg_alive(%rip), %rsi
    call puts
    mov $6, %rax
    imul $7, %rax          # rax = 42（IMUL r, imm8 の経路）
    movabs $0x20000, %rbx
    mov %rax, (%rbx)       # [0x20000] = 42
    push %rax
    pop %rcx               # rcx = 42（スタック経路）
    cmp $42, %rcx
    jne fail
    call sub_ok            # CALL/RET 経路
    lea msg_ok(%rip), %rsi
    call puts
    hlt
fail:
    lea msg_fail(%rip), %rsi
    call puts
    hlt
sub_ok:
    ret
puts:
    lodsb
    test %al, %al
    jz 1f
    out %al, %dx
    jmp puts
1:  ret
    .section .rodata
msg_alive: .asciz "X86_64 ALIVE\n"
msg_ok: .asciz "OK\n"
msg_fail: .asciz "FAIL\n"
