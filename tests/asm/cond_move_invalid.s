  # Opcode 10111 has no "always" form and no conditions above 18, so those
  # encodings must raise invalid-instruction and leave rA alone. A cmov or
  # set must also leave the flags alone. The handler counts faults in r1 and
  # skips them.
  .global _start
  .origin 0x200 # IVT EXC_INSTR (0x80 * 4)
  .fill EXC_INSTR

  .origin 0x400
  jmp _start
EXC_INSTR:
  add  r1, r1, 1
  mov  r30, epc
  add  r30, r30, 4
  mov  epc, r30
  rfe

_start:
  mov  r1 r0
  movi r2 5
  movi r3 9
  .fill 0xB8000043 # condition 0, cmov r2, r3
  .fill 0xBCC00440 # condition 19, set r2
  .fill 0xBFC00043 # condition 31, cmov r2, r3
  cmp  r2 5
  bnz  fail

  # flags from this cmp must survive the cmov and the set
  cmp  r2 r3           # 5 - 9: less, below, not zero
  cmovl r4 r3
  setb r5
  bge  fail
  bz   fail
  cmp  r4 9
  bnz  fail
  cmp  r5 1
  bnz  fail

  # set and cmov into r0 are discarded
  cmp  r2 r3
  setl r0
  cmovl r0 r3
  add  r1 r1 r0
  mode halt # should return 3
fail:
  movi r1 0xBAD
  mode halt
