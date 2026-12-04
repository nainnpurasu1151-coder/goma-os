// #PF（読み取り専用ページへの書き込み）テスト用ゲストプログラム。
// 組み立て: as --64 -o pfro.o pfro.s && objcopy -O binary pfro.o pfro.bin
// ロード先: 仮想アドレス 0x10000（恒等マッピング）。
// ハーネスは PT 変種のページテーブルを使い、ページ 0x20000 を読み取り専用にする。
// 期待する出力: "BEFORE\n" + "PFRO\n"（"AFTER\n" は出てはならない）。
// #PF のエラーコードは 0x3（P=1, W=1）で、CR2 = 0x20000。

    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg_before(%rip), %rsi
    call puts
    movabs $0x20000, %rax
    movq $0x1234, (%rax)  # ここで #PF（書き込み権限違反）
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
