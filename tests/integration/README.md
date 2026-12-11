# Integration scenarios

Run the workspace tests first:

```sh
cd ../../cpu && cargo test --workspace --all-targets
```

Scenario: `load_and_step` — build a synthetic PE in memory, map it with the
loader, step a basic block with the CPU translator, dispatch a Win32 API through
a registered thunk and verify guest memory and registers.

Scenario: `frame_present` — push input events, translate a clear/draw command
through the graphics layer, present to a heap surface and verify posted pixels.
