/* テスト用ゲストプログラムのリンカスクリプト。
   .text の直後に .rodata を詰めて配置する（ページ境界アライン無し）。
   起動アドレスはコマンドラインの -Ttext で与える。 */
SECTIONS {
  .text : { *(.text) }
  .rodata : { *(.rodata) }
}
