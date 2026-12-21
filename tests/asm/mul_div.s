  # Multiply, divide, remainder, and bit counts (register ALU ops 22-31 and
  # the mul immediate form). r1 counts the checks that passed; the first
  # failure stops the program, so a short count names the failing check.
  .global _start
  .origin 0x400
  jmp _start
_start:
  mov  r1 r0

  # 1: mul keeps the low half: 100000 * 100000 = 0x2_540BE400
  movi r2 100000
  mul  r4 r2 r2
  movi r5 0x540BE400
  cmp  r4 r5
  bnz  done
  add  r1 r1 1

  # 2: mulhu gives the high half of the same product
  mulhu r4 r2 r2
  cmp  r4 2
  bnz  done
  add  r1 r1 1

  # 3: mulh sign-extends: -100000 * 100000 = -0x2_540BE400, high half -3
  sub  r3 r0 r2
  mulh r4 r3 r2
  cmp  r4 -3
  bnz  done
  add  r1 r1 1

  # 4: mulhu treats the same bits as unsigned: 0xFFFFFFFF^2 >> 32
  movi r3 0xFFFFFFFF
  mulhu r4 r3 r3
  movi r5 0xFFFFFFFE
  cmp  r4 r5
  bnz  done
  add  r1 r1 1

  # 5: mul immediate is sign extended: 7 * -3
  movi r2 7
  mul  r4 r2 -3
  cmp  r4 -21
  bnz  done
  add  r1 r1 1

  # 6: mul sets Sign from the result and clears an incoming Carry
  add  r0 r3 r3        # 0xFFFFFFFF + 0xFFFFFFFF sets Carry
  mul  r4 r2 -3
  bc   done
  bns  done
  add  r1 r1 1

  # 7: mul sets Zero
  mul  r4 r2 r0
  bnz  done
  add  r1 r1 1

  # 8: div truncates toward zero: -7 / 2 = -3
  movi r2 -7
  movi r3 2
  div  r4 r2 r3
  bo   done            # an ordinary quotient clears Overflow
  cmp  r4 -3
  bnz  done
  add  r1 r1 1

  # 9: mod takes the dividend's sign: -7 % 2 = -1
  mod  r4 r2 r3
  cmp  r4 -1
  bnz  done
  add  r1 r1 1

  # 10: divu and modu read the same bits as 0xFFFFFFF9
  divu r4 r2 r3
  movi r5 0x7FFFFFFC
  cmp  r4 r5
  bnz  done
  modu r4 r2 r3
  cmp  r4 1
  bnz  done
  add  r1 r1 1

  # 11: dividing by zero returns all ones and sets Overflow
  div  r4 r2 r0
  bno  done
  cmp  r4 -1
  bnz  done
  divu r4 r2 r0
  bno  done
  cmp  r4 -1
  bnz  done
  add  r1 r1 1

  # 12: the remainder of a division by zero is the dividend
  mod  r4 r2 r0
  bno  done
  cmp  r4 r2
  bnz  done
  modu r4 r2 r0
  bno  done
  cmp  r4 r2
  bnz  done
  add  r1 r1 1

  # 13: 0x80000000 / -1 returns 0x80000000 remainder 0 with Overflow set
  movi r2 0x80000000
  movi r3 -1
  div  r4 r2 r3
  bno  done
  cmp  r4 r2
  bnz  done
  mod  r4 r2 r3
  bno  done
  bnz  done            # the remainder is 0, so mod sets Zero
  add  r1 r1 1

  # 14: divu sees 0x80000000 / 0xFFFFFFFF as an ordinary division
  divu r4 r2 r3
  bo   done
  bnz  done
  add  r1 r1 1

  # 15: bit counts of 0x00010000
  movi r2 0x00010000
  clz  r4 r2
  cmp  r4 15
  bnz  done
  ctz  r4 r2
  cmp  r4 16
  bnz  done
  popc r4 r2
  cmp  r4 1
  bnz  done
  add  r1 r1 1

  # 16: clz and ctz of zero are 32, popc of zero is 0
  clz  r4 r0
  cmp  r4 32
  bnz  done
  ctz  r4 r0
  cmp  r4 32
  bnz  done
  popc r4 r0
  bnz  done
  movi r2 0xF0F00001
  popc r4 r2
  cmp  r4 9
  bnz  done
  add  r1 r1 1

done:
  mode halt # should return 16
