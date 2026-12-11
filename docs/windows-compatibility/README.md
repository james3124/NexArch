# Windows compatibility layer

`crates/windows` implements the parts of Win32/NT that guest programs touch:

- page-granular `VirtualAlloc`/`VirtualFree`/`VirtualProtect` over committed
  host-backed regions, with real protection checks on every guest access;
- heaps, generational kernel handles, events, mutexes, semaphores and threads;
- environment variables, command line, paths, tick clock, debug output;
- SEH-style exception frames with install/uninstall and handler dispatch;
- an export dispatcher for kernel32, kernelbase, ntdll, user32 and advapi32.

`crates/loader` resolves PE imports against that dispatcher, processes base
relocations and TLS, and patches the guest IAT. Unresolved imports are errors:
nothing is silently stubbed to zero.
