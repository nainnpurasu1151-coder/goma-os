// #PF（NXページからのフェッチ）テスト用ゲストプログラム。
// 組み立て: as --64 -o nx.o nx.s && objcopy -O binary nx.o nx.bin
// ロード先: 仮想アドレス 0x10000（恒等マッピング）。
// ハーネスは PT 変種のページテーブルを使い、ページ 0x30000 を NX にする。
// 期待する出力: "BEFORE\n" + "PFNX\n"（"AFTER\n" は出てはならない）。
// #PF のエラーコードは 0x11（P=1, I/D=1）で、CR2 = 0x30000。

    .code64
    .text
    .globl _start
_start:
    mov $0x3f8, %dx
    lea msg_before(%rip), %rsi
    call puts
    movabs $0x30000, %rax
    jmp *%rax              # ここで #PF（NXページからのフェッチ）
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
