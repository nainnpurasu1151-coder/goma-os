// #UD テスト用ゲストプログラム。
// 組み立て: as --64 -o ud.o ud.s && objcopy -O binary ud.o ud.bin
// ロード先: 仮想アドレス 0x10000（恒等マッピング）。
// ud2 で #UD を起こす。ハーネスがベクタ6のゲートを handler_ud.bin（0x11000）へ向ける。
// 期待する出力: "BEFORE\n" + "UD\n"（"AFTER\n" は出てはならない）。

    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg_before(%rip), %rsi
    call puts
    ud2                    # ここで #UD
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
