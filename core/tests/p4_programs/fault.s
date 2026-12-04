// #PF テスト用ゲストプログラム。
// 組み立て: as --64 -o fault.o fault.s && objcopy -O binary fault.o fault.bin
// ロード先: 仮想アドレス 0x10000（恒等マッピング）。
// 未マップの正規アドレス 0x1_0000_0000 からのロードで #PF を起こす。
// ハーネスがベクタ14のゲートを handler_pf.bin（0x11000）へ向ける。
// 期待する出力: "BEFORE\n" + "PF\n"（"AFTER\n" は出てはならない）。
// #PF のエラーコードは 0x0（読み取り・不在ページ）で、CR2 = 0x1_0000_0000。

    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg_before(%rip), %rsi
    call puts
    movabs $0x100000000, %rax
    mov (%rax), %rax      # ここで #PF
    lea msg_after(%rip), %rsi
    call puts
    hlt
puts:
    lodsb
    test %al, %al
    jz 1f
    out %al, %dx
    jmp puts
1:  ret
    .section .rodata
msg_before: .asciz "BEFORE\n"
msg_after: .asciz "AFTER\n"
