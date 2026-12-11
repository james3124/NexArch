# CPU translation

`crates/cpu` implements the guest instruction engine:

- `decoder`: x86 and x86-64 instruction decoding (prefixes, ModRM/SIB, REX,
  relative branches, immediates) into a small `Instruction` record.
- `registers`: the 16 general-purpose registers, 8/16/32/64-bit aliases,
  arithmetic flags and the XMM save area.
- `executor`: an interpreter that implements the decoded opcodes over the
  shared `GuestMemory` contract, including stack, branches and string ops.
- `cache`: a bounded, epoch-aware basic-block translation cache with LRU
  eviction and range invalidation.
- `jit`: lowering of decoded basic blocks into canonical IR (`IrOp`) plus a
  memoized replay path. Native AArch64 machine-code emission is a future
  backend; the IR path is functional and covered by equivalence tests.

Translation accuracy is checked against the interpreter: a block lowered to IR
must leave the register file in the same state as direct execution. Unknown or
malformed bytes produce `NexError::Decode`, never a panic.
