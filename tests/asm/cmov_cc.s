  # cmov<cc> copies rB when its condition holds and leaves rA alone otherwise.
  # Each case sets the flags with one cmp, runs all 18 conditions into
  # r2..r19 (neither instruction may change the flags in between), and folds
  # those registers into a mask with bit n-1 for condition code n.
  # r1 counts the cases that matched; a mismatch stops early.
  .global _start
  .origin 0x400
  jmp _start

  # fold r2..r19 into r2, bit i from r(i+2)
combine:
  lsl  r3 r3 1
  or   r2 r2 r3
  lsl  r4 r4 2
  or   r2 r2 r4
  lsl  r5 r5 3
  or   r2 r2 r5
  lsl  r6 r6 4
  or   r2 r2 r6
  lsl  r7 r7 5
  or   r2 r2 r7
  lsl  r8 r8 6
  or   r2 r2 r8
  lsl  r9 r9 7
  or   r2 r2 r9
  lsl  r10 r10 8
  or   r2 r2 r10
  lsl  r11 r11 9
  or   r2 r2 r11
  lsl  r12 r12 10
  or   r2 r2 r12
  lsl  r13 r13 11
  or   r2 r2 r13
  lsl  r14 r14 12
  or   r2 r2 r14
  lsl  r15 r15 13
  or   r2 r2 r15
  lsl  r16 r16 14
  or   r2 r2 r16
  lsl  r17 r17 15
  or   r2 r2 r17
  lsl  r18 r18 16
  or   r2 r2 r18
  lsl  r19 r19 17
  or   r2 r2 r19
  ret

  # zero r2..r19 so a cmov that does not move leaves a 0 bit
clear:
  mov  r2 r0
  mov  r3 r0
  mov  r4 r0
  mov  r5 r0
  mov  r6 r0
  mov  r7 r0
  mov  r8 r0
  mov  r9 r0
  mov  r10 r0
  mov  r11 r0
  mov  r12 r0
  mov  r13 r0
  mov  r14 r0
  mov  r15 r0
  mov  r16 r0
  mov  r17 r0
  mov  r18 r0
  mov  r19 r0
  ret

_start:
  mov  r1 r0
  movi r22 1
  # 1 - 2: negative with borrow
  call clear
  movi r20 0x00000001
  movi r21 0x00000002
  cmp  r20 r21
  cmovz r2 r22
  cmovnz r3 r22
  cmovs r4 r22
  cmovns r5 r22
  cmovc r6 r22
  cmovnc r7 r22
  cmovo r8 r22
  cmovno r9 r22
  cmovps r10 r22
  cmovnps r11 r22
  cmovg r12 r22
  cmovge r13 r22
  cmovl r14 r22
  cmovle r15 r22
  cmova r16 r22
  cmovae r17 r22
  cmovb r18 r22
  cmovbe r19 r22
  call combine
  movi r3 0x332A6
  cmp  r2 r3
  bnz  done
  add  r1 r1 1
  # 2 - 2: zero
  call clear
  movi r20 0x00000002
  movi r21 0x00000002
  cmp  r20 r21
  cmovz r2 r22
  cmovnz r3 r22
  cmovs r4 r22
  cmovns r5 r22
  cmovc r6 r22
  cmovnc r7 r22
  cmovo r8 r22
  cmovno r9 r22
  cmovps r10 r22
  cmovnps r11 r22
  cmovg r12 r22
  cmovge r13 r22
  cmovl r14 r22
  cmovle r15 r22
  cmova r16 r22
  cmovae r17 r22
  cmovb r18 r22
  cmovbe r19 r22
  call combine
  movi r3 0x2AA99
  cmp  r2 r3
  bnz  done
  add  r1 r1 1
  # 2 - 1: positive
  call clear
  movi r20 0x00000002
  movi r21 0x00000001
  cmp  r20 r21
  cmovz r2 r22
  cmovnz r3 r22
  cmovs r4 r22
  cmovns r5 r22
  cmovc r6 r22
  cmovnc r7 r22
  cmovo r8 r22
  cmovno r9 r22
  cmovps r10 r22
  cmovnps r11 r22
  cmovg r12 r22
  cmovge r13 r22
  cmovl r14 r22
  cmovle r15 r22
  cmova r16 r22
  cmovae r17 r22
  cmovb r18 r22
  cmovbe r19 r22
  call combine
  movi r3 0x0CD9A
  cmp  r2 r3
  bnz  done
  add  r1 r1 1
  # 0x7FFFFFFF - (-1): signed overflow
  call clear
  movi r20 0x7FFFFFFF
  movi r21 0xFFFFFFFF
  cmp  r20 r21
  cmovz r2 r22
  cmovnz r3 r22
  cmovs r4 r22
  cmovns r5 r22
  cmovc r6 r22
  cmovnc r7 r22
  cmovo r8 r22
  cmovno r9 r22
  cmovps r10 r22
  cmovnps r11 r22
  cmovg r12 r22
  cmovge r13 r22
  cmovl r14 r22
  cmovle r15 r22
  cmova r16 r22
  cmovae r17 r22
  cmovb r18 r22
  cmovbe r19 r22
  call combine
  movi r3 0x30E66
  cmp  r2 r3
  bnz  done
  add  r1 r1 1
  # 0x80000000 - 1: signed overflow the other way
  call clear
  movi r20 0x80000000
  movi r21 0x00000001
  cmp  r20 r21
  cmovz r2 r22
  cmovnz r3 r22
  cmovs r4 r22
  cmovns r5 r22
  cmovc r6 r22
  cmovnc r7 r22
  cmovo r8 r22
  cmovno r9 r22
  cmovps r10 r22
  cmovnps r11 r22
  cmovg r12 r22
  cmovge r13 r22
  cmovl r14 r22
  cmovle r15 r22
  cmova r16 r22
  cmovae r17 r22
  cmovb r18 r22
  cmovbe r19 r22
  call combine
  movi r3 0x0F15A
  cmp  r2 r3
  bnz  done
  add  r1 r1 1
done:
  mode halt # should return 5
