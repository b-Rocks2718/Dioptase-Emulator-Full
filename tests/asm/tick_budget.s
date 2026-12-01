  # Halts on its fourth tick: one instruction per tick, no jump before _start.
  .global _start
  .origin 0x400
_start:
  add  r1 r0 1
  add  r1 r1 1
  add  r1 r1 1
  mode halt     # should return 3
