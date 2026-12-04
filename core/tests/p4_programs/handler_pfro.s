// #PF（読み取り専用ページ）ハンドラ（テスト用）。"PFRO\n" を出して停止する。
// 組み立て: as --64 -o handler_pfro.o handler_pfro.s && objcopy -O binary handler_pfro.o handler_pfro.bin
// ロード先: 仮想アドレス 0x11000。
    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg(%rip), %rsi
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
msg: .asciz "PFRO\n"
