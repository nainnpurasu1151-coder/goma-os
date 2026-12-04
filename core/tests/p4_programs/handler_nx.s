// #PF（NXページ）ハンドラ（テスト用）。"PFNX\n" を出して停止する。
// 組み立て: as --64 -o handler_nx.o handler_nx.s && objcopy -O binary handler_nx.o handler_nx.bin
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
msg: .asciz "PFNX\n"
