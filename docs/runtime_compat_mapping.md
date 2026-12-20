# Runtime Compatibility Mapping - what the reference games need beyond opcodes

Companion to `opcode_mapping.md`. That document covers the CPU instruction
surface; this one covers everything else a Windows game needs in order to run:
the DLL boundary, the Win32/CRT API surface, graphics, audio, input, networking
and COM/runtime services.

- Generated: 2026-12-07
- Reference games: the three titles under `/home/Project/games` (see below)
- winlator reference: `tools/winlator` (Wine + Box64)
- NexArch sources inspected:
  - `cpu/crates/windows/src/{api,opengl,glcompat,library,sync,memory,files,registry}.rs`
  - `cpu/crates/graphics/src/{d3d9,d3d10,d3d11,d3d12,dxgi,shaders,opengl,rasterizer}.rs`
  - `cpu/crates/audio/src/lib.rs`, `cpu/crates/input/src/lib.rs`
  - `cpu/crates/loader/src/{loader,dll,pe,imports}.rs`
  - `cpu/crates/nexarch-core/src/session.rs`

> **Re-verified 2026-12-11.** The export surface was re-measured against the
> current source (ApiFn table in `api.rs` plus the `k32extra`, `user32`,
> `gdi32`, `winmm`, `xinput`, `net`, `ole`, `shell32`, `version`, `security`,
> `crypt32`, `dsound`, D3D9/D3D11/D3D12 and CRT shim modules). Re-running the
> import classification over the three reference game trees with the §1
> literal-scan method (import slots, excluding ordinals and guest-shipped
> DLLs — including the shipped CRT runtime files, which the loader routes to
> the host CRT shim regardless) gives, slots covered/total: 6th Month
> **4,239 / 4,264**, Hokage **3,715 / 3,983**, NTR Kazoku **1,561 / 1,561
> (100%)**. Every main-module import set (kernel32, user32, gdi32, ws2_32,
> advapi32, winmm, ole32/oleaut32, shell32, version, imm32, setupapi,
> bcrypt, crypt32, secur32, ncrypt, hid, dxgi, opengl32) is now fully
> covered in all three games; the remaining literal misses are only the
> dispatch-canonicalised alias classes (`_o_*` private CRT aliases,
> `_CI*`/`_libm_sse2_*` math spellings, `__stdio_common_v*` family,
> `__p__environ`/`__doserrno` data symbols, `___lc_*_func` locale
> accessors), all of which dispatch to real implementations. Critical
> sections and SRW locks have been exported (§5.1). The §4 tables below are
> the 2026-12-11 per-module numbers; the Dec-07 snapshot counts are
> superseded.

## 1. Method

1. Every native PE (`.exe`/`.dll`) in each game tree is parsed with `pefile`.
   .NET/IL assemblies are detected through the COM descriptor and skipped for
   machine-code purposes, but their module names are still recorded.
2. Import tables are aggregated per module and normalised (leading `_`,
   `@stdcall` decorations and API-set prefixes removed).
3. Dynamic dependencies are recovered from DLL/API name strings in the
   binaries (`D3D11CreateDevice`, `CreateDXGIFactory`, `XInputGetState`,
   `waveOutOpen`, `dsound.dll`, `vulkan-1.dll`, ...).
4. Each imported symbol is classified against NexArch's actual export sets:
   - Win32: the `ApiFn` table in `windows/src/api.rs` plus the `k32extra`
     tail (64+ names), `user32`, `gdi32`, `winmm`, `xinput`, `net`, `ole`,
     `shell32`, `version`, `security`, `crypt32` and `dsound` modules
   - CRT: `Win32::dispatch_crt` into the `crtextra`/`crtprintf`/`crtmath`
     shims (plus session intercepts such as `qsort`/`bsearch`)
   - OpenGL/WGL/GLEW: ~205 entry points from `opengl.rs` + `glcompat.rs`
   - Everything else: no guest export registered.

"ok" below means the symbol name is present in NexArch's export table; it does
not prove a full implementation for every edge case. "missing" means no export
is registered, so `GetProcAddress`/the import thunk cannot resolve it.

## 2. Reference game profiles

| | 6th Month for You and Me | Hokage's Adopted Son | NTR Kazoku |
|---|---|---|---|
| Main exe | `Game.exe` (x86) | `HokagesAdoptedSon.exe` / `-32.exe` (x64/x86) | `NTR Kazoku.exe` (x64) |
| Engine | Cocos2d-x (C++) | Ren'Py 7 / Python 2.7 + pygame_sdl2 (SDL2) | Unity (Mono) |
| Scripting | JavaScript (mozjs-33) | Python 2.7 | C# / Mono |
| Graphics | OpenGL via GLEW | SDL2 renderer: OpenGL or D3D9/D3D11 | D3D11 (default), D3D12 optional |
| Audio | OpenAL32 + winmm | winmm/SDL audio | FMOD, winmm, dsound |
| Input | winmm joystick, xinput1_3 (shipped) | SDL2 → XInput/raw input | Unity Input System → XInput/HID |
| Networking | ws2_32 (54) | ws2_32 (53) | ws2_32 (53) |
| Media | libvlc (video playback) | pygame_sdl2 | Unity video (media foundation) |
| Shipped runtime DLLs | `libcocos2d`, `mozjs-33`, `OpenAL32`, `glew32`, `libvlc*`, `libcrypto/ssl`, `libcurl`, `sqlite3`, `uv`, `websockets`, `xinput1_3`, `msvcr110/120`, `msvcp120/140`, `vcruntime140`, `msvcrt` | `libpython2.7`, `librenpython`, `libgcc_s_sjlj-1`, `pygame_sdl2` set | `UnityPlayer`, `MonoBleedingEdge/mono-2.0-bdwgc`, `D3D12/D3D12Core`, `UnityCrashHandler64` |

Notes:
- The Cocos game ships its own `msvcrt`/`msvcr*`, but NexArch's loader routes
  MSVC/UCRT modules to the host CRT shim regardless of the file.
- Unity loads D3D11/D3D12 and XInput dynamically, so the static import counts
  (2 D3D11 functions, 3 DXGI functions) badly understate what it calls. The
  strings show `D3D11CreateDevice`, `D3D11On12CreateDevice`,
  `CreateDXGIFactory(1/2)`, `DXGIGetDebugInterface(1)`, `D3D12CreateDevice`,
  `D3D12SerializeRootSignature`, `D3D12GetInterface`, `D3D12RegisterLayers`,
  `XInputGetState`, `XInputGetCapabilities`, `XInputSetState`,
  `waveOut*`, `dsound.dll`, `vulkan-1.dll`.
- Ren'Py's SDL2 renderer probes `CreateDXGIFactory1`, `d3d9.dll`, `d3d11.dll`
  and XInput (`SDL_xinput.c`, `SDL_render_d3d11.c`).

## 3. Subsystem matrix

Status: **yes** = guest-facing surface exists; **partial** = internal model or
a subset of exports exists; **no** = nothing registered at the DLL boundary.

| Subsystem | 6th Month | Hokage | NTR Kazoku | NexArch asset | Status |
|---|---|---|---|---|---|
| PE32/PE32+ loading, imports, TLS, relocations | needed | needed | needed | `loader` crate | yes |
| Win32 core (memory/heap/files/registry/threads/sync) | needed | needed | needed | `windows::api` (ApiFn surface) + `k32extra` tail (64 exports) | partial |
| Critical sections / SRW locks / condition variables | needed | needed | needed | `windows::api` (`CRITICAL_SECTION` state map, `SRWLOCK` counter model, condvar generation) | yes |
| CRT (`msvcrt`, `msvcr*`, `msvcp*`, `vcruntime*`) | 3,791 imports | 1,561 | - | `dispatch_crt` + `crtextra`/`crtprintf`/`crtmath` shims | partial |
| C++ startup (`initterm`, `_initterm_e`, `amsg_exit`, `_getmainargs`) | needed | needed | needed | session `_initterm` intercept (`guest_initterm`); CRT data symbols (`_iob`, `_argv`, `_environ`) in `api.rs` | partial |
| user32 windowing / message loop / dialogs | 236 | 260 | 143 | window/class/message queue (`windows::user32`) + `GetDC`/`ReleaseDC` | partial |
| gdi32 (DC, bitmaps, fonts, blitting) | 28 | 72 | - | DC/bitmap/DIB/BitBlt (`windows::gdi32`) + pixel format | partial |
| OpenGL 1.x-4.x / WGL | 47 + GLEW | via SDL | 6 WGL | `opengl`/`glcompat` (~205) | yes |
| D3D9 device + COM | (VLC) | SDL9 renderer | - | guest COM objects (`d3d9.rs`: 121-slot device) + command translator | yes |
| D3D11 device + COM | - | SDL11 renderer | needed | guest COM surface (`d3d11.rs`: device/context/factory/adapter/swapchain, deferred contexts, instanced/indirect draws, compute dispatch) + translator | partial |
| D3D12 device + COM | - | - | optional | recording device/command lists (`d3d12.rs`) + translator; no execution drain | partial |
| DXGI factory/swapchain | - | `CreateDXGIFactory1` | needed | command translator + `CreateDXGIFactory(1/2)` returning a guest factory object | partial |
| Shader compilation (`D3DCompile`) / DXBC input | - | - | needed | DXBC translator exists | partial |
| waveOut audio | needed | needed | needed | `audio::WaveOut` mixer + `windows::winmm` exports | yes |
| OpenAL | shipped DLL | - | - | guest DLL | n/a |
| XInput | shipped DLL | via SDL | dynamic | `input` state model + `windows::xinput` exports | yes |
| DirectInput8 | - | - | - | - | no |
| HID (hid.dll) | - | - | 14 | synthetic inert device (`windows::api`) | partial |
| ws2_32 sockets | 54 | 53 | 53 | `windows::api` + `windows::net` (host-backed TCP/UDP sockets, `select`, WSA event masks, resolver and name helpers) | partial |
| ole32 / oleaut32 (COM, VARIANT, SAFEARRAY) | 12 | 11 | 28 | apartment init, `CoCreateGuid`, task allocator, `StringFromGUID2`, BSTR, real `VariantChangeType` conversions and `VariantClear` ownership, `PropVariantClear/Copy/ToString`, SAFEARRAY + `AccessData`/`UnaccessData`, per-thread `Get/SetErrorInfo`, `ProgIDFromCLSID`, `CoGetClassObject` | partial |
| imm32 (IME) | 7 | 9 | 8 | inert IME context (`ImmGet/ReleaseContext`, composition/status queries); every imported export is mapped | partial |
| shell32 | 11 | 11 | 13 | `windows::shell32`: folder paths, sandboxed `SHFileOperationW`, drag/drop queries, `ExtractIcon*`, `SHGetFileInfoW`, `ShellExecute(Ex)` models | partial |
| version.dll | 3 | 3 | 9 | full synthetic `VS_VERSIONINFO` tree (fixed info, `VarFileInfo\Translation`, `StringFileInfo` string table) parsed by `VerQueryValueA/W` | partial |
| advapi32 crypto (CryptoAPI) | 52 | 114 | 40 | registry (full imported set incl. legacy forms, save/load) + provider/hash (`SHA-1`/`MD5`) + security descriptors/SIDs/ACLs + access tokens + named-object security + event log + ETW | partial |
| bcrypt / crypt32 / secur32 / ncrypt | few | 19 | few | BCrypt algorithm provider + SHA-1/MD5 hash objects + AES key/encrypt/decrypt/export, `BCryptGenRandom`, Crypt32 X.509 certificate parsing/contexts and stores (system stores are empty), SSPI/NCrypt honest failure surfaces | partial |
| hid.dll | - | - | 14 | synthetic inert device | partial |

## 4. DLL boundary

### 6th Month (x86 Cocos)

Measured 2026-12-11 (literal scan; shipped guest DLLs excluded — see the
header note). Slots covered/total per module:

| Module | Slots | Covered | NexArch treatment |
|---|---:|---:|---|
| kernel32 | 3,074 | 3,074 | built-in shim + `k32extra` tail |
| user32 | 236 | 236 | `windows::user32` (177 exports) |
| ws2_32 | 204 | 204 | host-backed sockets (`net.rs`) |
| opengl32 | 79 | 79 | GL thunks |
| advapi32 | 52 | 52 | registry + crypto/security subset |
| winmm | 41 | 41 | native `winmm.dll` module: waveOut/waveIn/MCI/PlaySound/timers |
| gdi32 | 28 | 28 | DC/bitmap/DIB/blit/regions + pixel format |
| ole32 / oleaut32 | 21 | 20/20, 1/1 | COM/VARIANT/SAFEARRAY (`ole.rs`) |
| shell32 / version / imm32 / setupapi | 17/6/7/4 | all | as in §5.1 |
| glew32, openal32, libcocos2d, mozjs-33, libvlc*, libcrypto/ssl, libcurl, sqlite3, uv, websockets, xinput1_3, msvcrt/msvcr*/msvcp*/vcruntime140 (shipped files) | - | - | guest DLLs executed by NexArch (CRT runtimes routed to the host CRT shim) |

### Hokage's Adopted Son (x64 Ren'Py)

| Module | Slots | Covered | NexArch treatment |
|---|---:|---:|---|
| kernel32 | 1,641 | 1,641 | built-in shim + `k32extra` tail |
| user32 | 260 | 260 | `windows::user32` |
| ws2_32 | 187 | 187 | host-backed sockets (`net.rs`) |
| advapi32 | 104 | 104 | registry (full imported set) + crypto/security |
| gdi32 | 72 | 72 | DC/bitmap/DIB/blit/regions + pixel format |
| winmm | 45 | 45 | native `winmm.dll` module |
| shell32 / imm32 / ole32 / oleaut32 / setupapi / bcrypt / secur32 / version | 20/18/13/10/12/6/7/6 | all | as in §5.1 |
| dxgi / delay d3d9 | 2/10 | 2/10 | D3D11/DXGI + D3D9 guest COM surfaces |
| crypt32 | 9 | 9 | X.509 parsing/contexts/stores (`crypt32.rs`) |
| libpython2.7 / librenpython (guest imports) | 478/4 | - | shipped guest DLLs |

### NTR Kazoku (x64 Unity)

| Module | Slots | Covered | NexArch treatment |
|---|---:|---:|---|
| kernel32 | 770 | 770 | built-in shim + `k32extra` tail |
| user32 | 143 | 143 | `windows::user32` |
| ws2_32 | 87 | 87 | host-backed sockets (`net.rs`) |
| advapi32 | 40 | 40 | registry + crypto/security subset |
| winmm | 28 | 28 | native `winmm.dll` module |
| ole32 / oleaut32 / shell32 / version / imm32 / setupapi / hid | 21/10/13/9/8/5/14 | all | as in §5.1 |
| dxgi | 3 | 3 | `CreateDXGIFactory(1/2)` guest COM objects |
| d3d11 (dynamic) | - | - | `D3D11CreateDevice` guest COM surface (`d3d11.rs`) |
| gdi32 / bcrypt / crypt32 / opengl32 | 5/5/7/6 | all | as in §5.1 |
| UnityPlayer, MonoBleedingEdge, D3D12Core, mscoree (CLR host) | - | - | guest DLLs executed by NexArch |

Totals per game (all modules, literal scan 2026-12-11): 6th Month 4,239 /
4,264 slots covered; Hokage 3,715 / 3,983; NTR Kazoku 1,561 / 1,561.
Ordinals and guest-DLL imports are excluded; see the header note on the
remaining false-positive classes. Per-binary detail for the Ren'Py tree is
in `renpy_runtime_mapping.md` Appendix B. The Unity runtime view (boot
path, dynamic graphics demand map, launcher-side packaging conventions)
is in `unity_runtime_mapping.md`.

## 5. Win32 API surface

### 5.1 Implemented (`ApiFn` table plus per-module surfaces, as of 2026-12-10)

| Family | Exports |
|---|---|
| Error/state | `GetLastError`, `SetLastError` |
| Memory | `VirtualAlloc`, `VirtualFree`, `VirtualProtect`, `VirtualQuery`, `GlobalMemoryStatusEx` |
| Heap | `HeapCreate/Alloc/Free/ReAlloc/Size/Destroy`, `GetProcessHeap` |
| Modules | `LoadLibraryA/W`, `FreeLibrary`, `GetModuleHandleA/W`, `GetModuleFileNameA/W`, `GetProcAddress`, `SetDllDirectoryA/W`, `GetDllDirectoryA/W`, `AddDllDirectory`, `RemoveDllDirectory`, `SetDefaultDllDirectories` - the loader search order follows Windows (application directory, system directories, DLL directories, current directory unless removed, `PATH`), and `LoadLibraryExA/W` honours the `LOAD_LIBRARY_SEARCH_{DLL_LOAD_DIR,APPLICATION_DIR,USER_DIRS,SYSTEM32,DEFAULT_DIRS}` flags |
| Process | `GetCurrentProcess(Id)`, `GetProcessId`, `OpenProcess`, `TerminateProcess`, `CreateProcessA/W`, `GetExitCodeProcess`, `ExitProcess` |
| Thread | `CreateThread`, `Suspend/Resume/TerminateThread`, `ExitThread`, `GetExitCodeThread`, `GetCurrentThread(Id)`, `GetThreadId`, `Set/GetThreadPriority`, `SwitchToThread`, `Set/GetThreadDescription`, `QueueUserWorkItem` |
| Sync | `CreateEventA/W`, `Set/Reset/PulseEvent`, `OpenEventA/W`, `CreateMutexA/W`, `ReleaseMutex`, `OpenMutexA/W`, `CreateSemaphoreA/W`, `ReleaseSemaphore`, `OpenSemaphoreA/W`, `WaitForSingleObject`, `WaitForMultipleObjects`, `DuplicateHandle`, `CloseHandle`, `InitializeCriticalSection(AndSpinCount)`, `Enter/Leave/Delete/TryEnterCriticalSection`, `InitializeSRWLock`, `Acquire/Release/TryAcquireSRWLockExclusive/Shared`, `InitializeConditionVariable`, `SleepConditionVariableCS/SRW`, `Wake(All)ConditionVariable`, `EncodePointer`, `DecodePointer` |
| TLS | `TlsAlloc/Free/SetValue/GetValue` |
| Files | `CreateFileA/W`, `ReadFile`, `WriteFile`, `SetFilePointer(Ex)`, `GetFileSize(Ex)`, attributes, `DeleteFileA/W`, `Create/RemoveDirectoryA/W`, `GetFileType`, `FlushFileBuffers`, `SetEndOfFile`, `GetFullPathNameA/W` |
| Console/env | `GetEnvironmentVariableA/W`, `SetEnvironmentVariableA/W`, `GetCommandLineA/W`, `Get/SetCurrentDirectoryA/W`, `OutputDebugStringA` |
| Registry | `RegOpenKeyExA/W`, `RegCreateKeyExA/W`, `RegCloseKey`, `RegSetValue(Ex)A/W`, `RegQueryValueExA/W`, `RegDeleteValueA/W`, `RegDeleteKey(Ex)A/W`, `RegEnumValueA/W`, `RegEnumKeyExA/W`, legacy `RegCreateKeyA/W` + `RegQueryValueA/W`, `RegFlushKey`, `RegQueryInfoKeyA/W`, `RegConnectRegistryA/W` (local-machine form), `RegLoadKeyA/W`/`RegSaveKeyA/W` (subtree snapshot roundtrip), `GetUserNameA/W` |
| Time | `GetTickCount(64)`, `timeGetTime`, `QueryPerformanceCounter/Frequency`, `GetSystemTimeAsFileTime`, `GetSystemTime`, `GetLocalTime` |
| Strings | `MultiByteToWideChar`, `WideCharToMultiByte` |
| Winsock (`ws2_32`) | `WSAStartup`, `WSACleanup`, `WSAGetLastError`, `WSASetLastError`, `__WSAFDIsSet`, `htons`, `htonl`, `ntohs`, `ntohl`, `socket`, `closesocket`, `ioctlsocket`, `WSAIoctl` (`FIONBIO`, `FIONREAD`, `FIOASYNC`), `select`, `WSACreateEvent`, `WSACloseEvent`, `WSASetEvent`, `WSAResetEvent`, `WSAEventSelect`, `WSAEnumNetworkEvents`, `WSAWaitForMultipleEvents`, `connect`, `send`, `recv`, `WSASend`, `WSARecv`, `sendto`, `recvfrom`, `shutdown`, `bind`, `listen`, `accept`, `setsockopt`, `getsockopt` (`SO_ERROR`, `SO_TYPE`, `SO_LINGER`, `SO_RCVBUF`/`SO_SNDBUF`, `SO_REUSEADDR`, `SO_KEEPALIVE`, `TCP_NODELAY`), `getpeername`, `getsockname`, `getaddrinfo`/`GetAddrInfoW`, `freeaddrinfo`, `GetAddrInfoExW`, `FreeAddrInfoEx`/`FreeAddrInfoW`, `getnameinfo`, `gethostname`, `gethostbyname`, `gethostbyaddr`, `getprotobyname`, `getservbyname`, `getservbyport`, `inet_addr`, `inet_ntoa`; guest sockets own non-blocking host `TcpStream`/`TcpListener`/`UdpSocket` objects when the host allows it (falling back to the in-memory loopback model), and blocking calls return `WSAEWOULDBLOCK` while recording scheduler events/waits |
| Crypto (`bcrypt`) | `BCryptOpen/CloseAlgorithmProvider` (`SHA1`, `MD5`, `AES`), `BCryptCreateHash`, `BCryptHashData`, `BCryptFinishHash` (SHA-1/MD5), `BCryptDestroyHash`, `BCryptGetProperty` (`HashDigestLength`, `BlockLength`, `KeyLength`, `ObjectLength`), `BCryptGenRandom`, `BCryptGenerateSymmetricKey`, `BCryptImportKey`/`BCryptExportKey` (`KeyDataBlob`), `BCryptEncrypt`/`BCryptDecrypt` (AES ECB/CBC, optional PKCS#7 padding, IV updated in place), `BCryptSetProperty` (`ChainingMode`), `BCryptDestroyKey` |
| Crypto (`advapi32`) | `CryptAcquireContextA/W`, `CryptReleaseContext`, `CryptGenRandom` (deterministic stream), `CryptCreateHash`, `CryptHashData`, `CryptGetHashParam` (`CALG_SHA1` and `CALG_MD5`), `CryptDestroyHash`; security descriptors (`InitializeSecurityDescriptor`, `Set/GetSecurityDescriptorDacl/Owner/Group/Sacl/Control`, `IsValidSecurityDescriptor`), SIDs (`AllocateAndInitializeSid`, `FreeSid`, `CopySid`, `GetLengthSid`, `GetSidSubAuthority`, `IsValidSid`, `ConvertStringSidToSidW`), ACLs (`InitializeAcl`, `IsValidAcl`, `SetEntriesInAclA/W`), object security (`Get/SetSecurityInfo`), `BuildTrusteeWithSidW`, event log (`RegisterEventSourceW`, `ReportEventW`, `DeregisterEventSource`) |
| Certificates (`crypt32`) | `CertOpenSystemStoreA/W`, `CertOpenStore`, `CertCloseStore`, `CertCreateCertificateContext`, `CertEnumCertificatesInStore`, `CertAddEncodedCertificateToStore`, `CertAddCertificateContextToStore`, `CertDuplicateCertificateContext`, `CertFreeCertificateContext` - real X.509 DER parsed into guest `CERT_CONTEXT`/`CERT_INFO` (serial, algorithms, issuer/subject names, validity, public key, unique ids, extensions) for both guest pointer widths; stores honour the `CERT_STORE_ADD_*` dispositions |
| HID (`hid.dll`) | `HidD_GetAttributes`, `HidD_GetHidGuid`, `HidD_GetManufacturer/Product/SerialNumberString`, `HidD_Get/FreePreparsedData`, `HidP_GetCaps`, `HidP_GetButtonCaps`, `HidP_GetValueCaps`, `HidP_MaxDataListLength`, `HidP_GetData`, `HidP_SetUsageValue`, `HidP_SetUsages` |
| D3D11/DXGI (`d3d11`, `dxgi`) | `D3D11CreateDevice`, `D3D11On12CreateDevice`, `CreateDXGIFactory(1/2)` returning guest COM objects whose vtable slots are guest-pointer sized (x86/x64): `ID3D11Device` (44 slots), `ID3D11DeviceContext` (120), `IDXGIFactory(1/2)` (25), `IDXGIAdapter`, `IDXGIDevice`, `IDXGISwapChain` (16), `ID3D11Buffer`/`ID3D11Texture2D`, shaders, input layouts, sampler/rasterizer/blend/depth-stencil states, queries and render-target/shader-resource/depth-stencil views. Device methods: `CreateBuffer`, `CreateTexture2D`, `CreateShaderResource/RenderTarget/DepthStencilView`, `CreateInputLayout`, `CreateVertex/PixelShader`, `CreateSampler/Rasterizer/Blend/DepthStencilState`, `CreateQuery`, `CheckFormatSupport`, `GetFeatureLevel`, `GetCreationFlags`, `GetDeviceRemovedReason`, exception mode and `GetImmediateContext`. Context methods: VS/PS/GS shader, constant-buffer, shader-resource and sampler binds, input layout, vertex/index buffers, primitive topology, render targets (including the render-target part of `OMSetRenderTargetsAndUnorderedAccessViews`), blend/depth-stencil/rasterizer state, viewport/scissor forwarding (every draw is preceded by a full-surface viewport and a scissor-off reset so 3D draws stay accepted), `Map`/`Unmap`, `UpdateSubresource`, `CopyResource`, `ClearRenderTargetView`, `ClearDepthStencilView`, `Flush`, `Begin`/`End`/`GetData` query results, and `Draw`/`DrawIndexed`, which queue a full D3D11 token stream (layout, bindings, shaders, state and inline vertex data decoded through the input layout) that `Present` drains into the graphics translator; guest textures and constant buffers are mirrored into the engine texture arena / managed resource store. DXGI: `EnumAdapters(1)`, `GetDesc`, `CheckInterfaceSupport`, `GetAdapter`, `CreateSwapChain`, `GetBuffer`, `GetDesc`, `ResizeBuffers`, `GetDevice`, `GetParent`, and `Present` (session flush to the surface); remaining slots return `E_NOTIMPL` |
| D3D9/D3D12 (`d3d9`, `d3d12`, `d3dcompiler_47`) | `Direct3DCreate9` returning guest COM objects: `IDirect3D9` (16 slots), `IDirect3DDevice9` (121 slots), `IDirect3DTexture9`/`VertexBuffer9`/`IndexBuffer9`/`Surface9`/`SwapChain9` and vertex-/pixel-shader/vertex-declaration vtables, with pointer-width-correct entries and x86 `thiscall`. Device calls route into the `d3d9` command translator (`Set/GetRenderState`, `Set/GetTexture`, `Set/GetTextureStageState`, `Set/GetSamplerState`, `Set/GetTransform`, `Set/GetViewport`, `Set/GetScissorRect`, `Set/GetMaterial`, `SetFVF`, `SetVertexDeclaration`, `SetStreamSource`, `SetIndices`, `DrawPrimitive(UP)`, `DrawIndexedPrimitive(UP)`, `Clear`, `Present`, `Begin/EndScene`, `CreateTexture`, `Create(Vertex|Index)Buffer`, `GetBackBuffer`, `Create(Vertex|Pixel)Shader`): FVF vertex streams are decoded into the translator's inline token format and `Present` is drained by the session into the surface. `D3D12CreateDevice` returns `ID3D12Device` (command queue/allocator/graphics command list/root signature/fence); command lists record into the `d3d12` translator and flush on `ExecuteCommandLists`. `D3D12GetInterface` reports `CLASS_E_CLASSNOTAVAILABLE`; `D3D12SerializeRootSignature`, `D3DCompile` and `D3DCompile2` fail honestly (`E_FAIL`, diagnostic `ID3DBlob`, `last_error`); `D3DCreateBlob` returns a guest-backed `ID3DBlob` |
| Version (`version.dll`) | `GetFileVersionInfoSizeA/W`, `GetFileVersionInfoA/W`, `VerQueryValueA/W` - root `\` (`VS_FIXEDFILEINFO` 1.0.0.0), `\VarFileInfo\Translation` (0409/04B0) and `\StringFileInfo\040904B0\<name>` (`FileDescription`, `ProductName`, ...), parsed from the guest block |
| Shell (`shell32`) | `SHGetFolderPathA/W`/`SHGetSpecialFolderPathW`/`SHGetKnownFolderPath` (sandbox root), `ShellExecuteA/W`/`ShellExecuteExW` (report success without launching), `CommandLineToArgvW`, `SHFileOperationW` (sandboxed copy/move/delete/rename), `DragAcceptFiles`/`DragQueryFileW`/`DragQueryPoint`/`DragFinish` (empty drop list), `ExtractIconW`/`ExtractIconExW` (no icon model), `SHCreateDirectoryExW`, `SHGetFileInfoW` |
| IME (`imm32`) | `ImmGetContext`/`ImmReleaseContext`, `ImmAssociateContext(Ex)`, `ImmGet/SetCompositionStringW`, `ImmNotifyIME`, `ImmSetCandidateWindow`, `ImmGetCandidateListW`, `ImmSetCompositionWindow`, `ImmGetConversionStatus`, `ImmGetIMEFileNameA` (writes an empty name), `ImmSetOpenStatus` - inert context, no composition state |
| COM (`ole32`/`oleaut32`) | `CoInitialize(Ex)`, `CoUninitialize`, `CoCreateGuid`, `CoTaskMemAlloc/Free/Realloc`, `StringFromGUID2`, `IIDFromString`, `CoCreateInstance` (class registry; D3D11 device/context classes), `CoGetClassObject`, `CoGetApartmentType`, `CoSetProxyBlanket`, `ProgIDFromCLSID` (registry lookup), `SysAllocString(Len)`, `SysFreeString`, `SysStringLen`, `VariantInit`, `VariantClear`, `VariantChangeType` (I1/I2/I4/I8/UI1/UI2/UI4/UI8/R4/R8/BSTR/BOOL/LPSTR/LPWSTR), `Get/SetErrorInfo` (per thread), `PropVariantClear/Copy/ToString`, `SafeArrayCreate/Destroy/GetDim/GetLBound/GetUBound/PtrOfIndex/PutElement/AccessData/UnaccessData` |
| Audio (`winmm`) | `waveOutOpen/Close/PrepareHeader/UnprepareHeader/Write/Reset/Pause/Restart/GetPosition/GetVolume/SetVolume/GetNumDevs/GetDevCapsA/W/GetID/GetErrorTextA/W/Message/Get/SetPlaybackRate/Get/SetPitch`, `waveInOpen/Close/PrepareHeader/UnprepareHeader/AddBuffer/Start/Stop/Reset/GetPosition/GetNumDevs/GetDevCapsA/W/GetErrorTextA/W/Message`, `timeBeginPeriod`, `timeEndPeriod`, `timeSetEvent`, `timeKillEvent`, `timeGetTime`, `timeGetDevCaps`, `mciSendStringA/W`, `mciSendCommandA/W`, `mciGetErrorStringA/W`, `PlaySoundA/W`, `sndPlaySoundA/W` - playback decodes PCM into `audio::WaveOut`, `waveIn` is a silent capture device, MCI drives WAV elements, timers fire event callbacks |
| Input (`xinput1_3`, `xinput1_4`, `xinput9_1_0`) | `XInputGetState`, `XInputSetState`, `XInputGetCapabilities`, `XInputEnable`, `XInputGetBatteryInformation`, `XInputGetKeystroke`, `XInputGetDSoundAudioDeviceGuids` (1_3 only) - backed by `input::InputState`; slot 0 is the keyboard pad, vibration is stored per slot |
| Kernel32 tail (`kernel32`) | `GetACP`, `GetOEMCP`, `GetCPInfo`, `IsDBCSLeadByte(Ex)`, `IsValidCodePage`, `IsValidLocale`, `GetUser/SystemDefaultLCID`, `GetUser/SystemDefaultUILanguage`, `GetLocaleInfoA/W`, `GetStringTypeA/W`, `LCMapStringA/W`, `CompareStringA/W`, `EnumSystemLocalesA/W` (callback driven by the session), `GetFileAttributesExA/W`, `FindFirstFileExA/W`, `GetTempPathA/W`, `MoveFileExA/W`, `CopyFileA/W`, `LockFileEx`, `UnlockFileEx`, `CreateFileMappingA/W`, `OpenFileMappingA/W`, `MapViewOfFile(Ex)`, `UnmapViewOfFile`, `FlushViewOfFile`, `Get/SetStdHandle`, `WriteConsoleA/W`, `ReadConsoleA/W`, `Get/SetConsoleMode`, `GetConsoleOutputCP/CP`, `ExpandEnvironmentStringsA/W`, `GetEnvironmentStringsA/W`, `FreeEnvironmentStringsA/W`, `LoadLibraryExA/W`, `GetModuleHandleExA/W`, `SystemTimeToFileTime`, `FileTimeToSystemTime`, `GetTimeZoneInformation`, `Beep`, `AreFileApisANSI`, `GetLogicalDrives`, `GetDriveTypeA/W`, `GetDiskFreeSpaceA/W`, `CancelIoEx`, `CancelSynchronousIo`, `LockFile`, `UnlockFile`, `FileTimeToLocalFileTime`, `LocalFileTimeToFileTime`, `HeapValidate`, `HeapCompact`, `HeapWalk`, `HeapQueryInformation`, `HeapSetInformation`, `SetLocalTime`, `EnumSystemLocalesA`, `SetThreadStackGuarantee` - 64+ exports registered into the existing kernel32 native module by `windows::k32extra` |
| CRT tail (`msvcrt`/`msvcr*`/`ucrtbase`/api-sets) | `getenv`, `atoi`, `atol`, `atoi64`, `strtol`, `strtoul`, `strtoll`, `strtoull`, `strerror`, `wcslen`, `wcscmp`, `wcsncmp`, `wcsicmp`, `wcsnicmp`, `wcscpy`, `wcscat`, `wcsstr`, `wcschr`, `wcsrchr`, `wcsxfrm`, `wcscoll`, `stricmp`, `strnicmp`, `strcspn`, `strspn`, `strpbrk`, `strcoll`, `strxfrm`, `mbstowcs`, `wcstombs`, `rand`, `srand`, `rand_s`, `time`, `time64`, `gmtime64`, `localtime64`, `gmtime64_s`, `localtime64_s`, `mktime`, `mktime64`, `clock`, `lseeki64`, `lseek`, `commit`, `access`, `unlink`, `wunlink`, `remove`, `wremove`, `mkdir`, `wmkdir`, `rmdir`, `rename`, `wrename`, `getcwd`, `chmod`, `umask`, `setjmp`/`__intrinsic_setjmpex`/`longjmp` (session capture-restore), `_fseeki64`, `_ftelli64`, `_sopen`, `_wsopen`, `_wfopen`, `_wopen`, `_i64toa`, `_ui64toa`, `_ultoa`, `_ltoa`, `_itoa`, `_strlwr`, `_strrev`, `_strupr`, `_assert`, `_locking`, `clearerr`, `fgetpos`, `fsetpos`, `tmpfile`, `tmpnam`, `_tempnam`, `_setmode`, `_kbhit`, `_dup`, `_dup2`, `strtok`, `raise` (session signal drain), `system`, `_spawnv`, `_spawnve`, `_execv`, `_execve`, `_cwait`, `__sys_errlist`, `__sys_nerr`, `_getwch`, `_getwche`, `_putwch`, `_ungetch`, `_ungetwch`, `_mbstrlen`, `_heapmin`, `qsort`/`bsearch` (session intercepts executing the guest comparator over the guest array), `_beginthreadex`/`_endthreadex` (CreateThread/ExitThread delegation) - dispatched from `dispatch_crt` into `windows::crtextra` (sorts/threads intercepted in the session) |
| Info | `GetSystemInfo` |

### 5.2 Missing but imported by the reference games

**kernel32** (distinct missing symbols: **0 / 0 / 0** for 6th Month /
Hokage / NTR Kazoku by the 2026-12-11 literal scan; slot coverage in §4):
- DLL search directories: `SetDllDirectoryA/W`, `GetDllDirectoryA/W`,
  `AddDllDirectory`, `RemoveDllDirectory` and `SetDefaultDllDirectories`
  are exported (§5.1); the loader resolves DLLs in the Windows order and
  honours the `LOAD_LIBRARY_SEARCH_*` flags of `LoadLibraryEx`, so a
  launcher that points `SetDllDirectory` at its bundled runtime directory
  finds `librenpython.dll`/`libpython2.7.dll` there.
- SEH/unwind: `RtlAddFunctionTable`/`RtlDeleteFunctionTable` (guest
  `RUNTIME_FUNCTION` arrays registered into the session's unwind registry, so
  `RtlLookupFunctionEntry` and `RtlVirtualUnwind` cover dynamically generated
  code), `RtlInstallFunctionTableCallback` (lazy provider invoked as guest
  code), `RtlPcToFileHeader` (PC → loaded-module base through the
  pointer-sized out parameter), `RtlLookupFunctionEntry`, `RtlCaptureContext`,
  `RtlVirtualUnwind` (restores the frame, pops the return address and reports
  the establisher frame/handler data) and `RaiseException` are handled at the
  session layer. `RtlUnwind(Ex)` resets the guest chain but does not yet
  invoke termination handlers. `SetUnhandledExceptionFilter` and
  `UnhandledExceptionFilter` keep the stored-filter model.
- Thread/sync: `InitOnceBeginInitialize`, `InitOnceComplete` and
  `InitOnceExecuteOnce` are handled at the session layer with a per-`INIT_ONCE`
  pending/complete state table; waiters park through the CPU scheduler (the
  same wait path as `GetMessage`) and wake with the completed context, or with
  ownership to retry after `INIT_ONCE_INIT_FAILED`. `InitializeSRWLock` is an
  `ApiFn` over the SRWLOCK counter model.
- Locale/string, file search and information, temp paths, module-handle,
  console, environment-block and time-conversion imports now dispatch through
  `windows::k32extra` (§5.1); `InitializeSListHead` and
  `WaitForSingleObjectEx` are exported as well.

**user32** (distinct missing: **0 / 0 / 0**; slot coverage 236/236,
260/260, 143/143). Implemented now (`windows::user32`):
`RegisterClassA/W`, `CreateWindowExA/W`, `DestroyWindow`, `DefWindowProcA/W`,
`ShowWindow`, `SetWindowPos`, `SetWindowTextA/W`, `GetClientRect`,
`InvalidateRect`, `GetMessageA/W`, `PeekMessageA/W`, `DispatchMessageA/W`,
`TranslateMessage`, `PostMessageA/W`, `MessageBoxA/W`, `GetSystemMetrics`,
`GetDesktopWindow`, `GetActiveWindow`, `GetCursorPos`, `GetKeyState`.
Also implemented: `Get/SetWindowLongA/W`, `SetTimer`, `KillTimer`,
`SetCapture`, `ReleaseCapture`, `MapVirtualKeyA/W`, `OffsetRect`,
`SetForegroundWindow`, `EnumWindows`/`EnumThreadWindows` (the callback runs
as guest code through the session), and `DialogBoxParamA/W` + `EndDialog`
(modal dialog procedure invoked with `WM_INITDIALOG`, then a bounded message
pump until `EndDialog` records the result).
`LookupIconIdFromDirectory(Ex)` picks the best-matching icon id from a
`GRPICONDIR` block. No imported user32 export in the reference games is left
unmapped. `SendMessage*` and `DispatchMessage*` re-enter
the window procedure at the session layer (`call_guest_function`), so a
registered `WndProc` actually runs and its return value reaches the caller.
`GetMessage*` blocks on the scheduler wait path: when the filtered queue is
empty, a scheduler-managed guest thread is parked until `PostMessage`/
`PostQuitMessage`/`DestroyWindow` queue a message (it receives `WM_NULL` so
its loop iterates again), and retrieving `WM_QUIT` returns 0. The main
executor thread is outside the CPU scheduler and keeps the idle-`WM_QUIT`
fallback so a single-threaded loop still terminates.

**gdi32**. Implemented now (`windows::gdi32`): `CreateCompatibleDC`,
`CreateCompatibleBitmap`, `CreateDIBSection`, `SelectObject`, `DeleteObject`,
`DeleteDC`, `BitBlt` and `StretchBlt` (`SRCCOPY`), `CreateBitmap`,
`Get/SetDIBits` (32-bpp, bottom-up aware), `SetBkMode`, `SetTextColor`,
`TextOutA/W` (rasterised through the built-in 8x8 ASCII font),
`GetStockObject`, `CreateSolidBrush`, `CreatePen`, `CreateFontA/W`,
`GetDeviceCaps`, `FillRect`, `GetTextExtentPoint32A/W`, plus the
pixel-format functions, `CreateDIBitmap`, regions (`CreateRectRgn`,
`CombineRgn`, `GetRgnBox`, `FillRgn`, `FrameRgn`, `SelectClipRgn`), gamma
ramps, and inert font-resource calls (`AddFontResourceA/W` adds nothing,
`RemoveFontResourceA/W` succeeds, `EnumFontFamiliesExA/W` enumerates none).
Still missing: real font outlines (the 8×8 raster font stands in);
`GetObjectA/W` fills BITMAP/LOGBRUSH/LOGFONTW from the object model.

**advapi32 / bcrypt / crypt32 / secur32 / ncrypt**. Implemented now:
`CryptAcquireContextA/W`, `CryptReleaseContext`, `CryptGenRandom`,
`CryptCreateHash`, `CryptHashData`, `CryptGetHashParam` (real SHA-1/MD5,
`CALG_SHA1`/`CALG_MD5`; other algorithms return `ERROR_NOT_SUPPORTED`),
`CryptDestroyHash`; the security tail (`InitializeSecurityDescriptor`,
`Set/GetSecurityDescriptorDacl`, `GetSecurityDescriptorOwner/Group/Sacl/
Control`, `IsValidSecurityDescriptor`, `InitializeAcl`, `IsValidAcl`,
`AllocateAndInitializeSid`, `FreeSid`, `CopySid`, `GetLengthSid`,
`GetSidSubAuthority`, `IsValidSid`, `ConvertStringSidToSidW`,
`SetEntriesInAclA/W`, `GetSecurityInfo`, `SetSecurityInfo`,
`BuildTrusteeWithSidW`) and the event log (`RegisterEventSourceW`,
`ReportEventW`, `DeregisterEventSource`). ACLs are recorded, not enforced -
the sandbox policy remains the only access control. `secur32` (SSPI) and
`ncrypt` exports are mapped but report honest failure codes
(`SEC_E_UNSUPPORTED_FUNCTION`, `SEC_E_SECPKG_NOT_FOUND`, `NTE_*`) because no
TLS stack or persisted key store exists. The registry surface now covers
the full imported set (§5.1, including legacy forms and
`RegQueryInfoKey`/`RegSaveKey`/`RegLoadKey`). Basic named-object security
and token APIs exist, but `RegNotifyChangeKeyValue` and full named-object
security persistence remain unfinished. `CreateProcessAsUserW` delegates to
the existing `CreateProcessW` model without user switching. CryptoAPI and
BCrypt hashing now support MD5, SHA-1, SHA-256 and SHA-512, with
known-answer tests for the SHA-2 paths. Crypt32 now parses
real X.509 DER: `CertCreateCertificateContext` builds guest
`CERT_CONTEXT`/`CERT_INFO` structures, and `CertEnumCertificatesInStore`,
`CertAddEncodedCertificateToStore`, `CertAddCertificateContextToStore`,
`CertDuplicateCertificateContext` and `CertFreeCertificateContext` operate
on in-memory and system stores (system stores open empty). Chain building
(`CertGetCertificateChain`) and policy verification
(`CertVerifyCertificateChainPolicy`) remain approximations.
**shell32**. Implemented now (`windows::shell32`): `ShellExecuteA/W` and
`ShellExecuteExW` (return a success code without launching anything),
`SHGetFolderPathA/W`, `SHGetSpecialFolderPathW`, `SHGetKnownFolderPath` (all
return the sandbox root), `CommandLineToArgvW`, sandboxed `SHFileOperationW`
(copy/move/delete/rename inside the file sandbox; no recycle bin, wildcards
or progress UI), `DragAcceptFiles`/`DragQueryFileW`/`DragQueryPoint`/
`DragFinish` (an empty drop list - no `WM_DROPFILES` source exists),
`ExtractIconW`/`ExtractIconExW` (zero icons - no HICON model),
`SHCreateDirectoryExW` and `SHGetFileInfoW` (attributes/display/type name;
icon fields are empty). Still missing: real icon extraction from PE
resources and dropped-file delivery.
**ole32/oleaut32**. Implemented now (`windows::ole`): `CoInitialize(Ex)`,
`CoUninitialize`, `CoCreateGuid`, `CoTaskMemAlloc/Free/Realloc`,
`StringFromGUID2`, `SysAllocString(Len)`, `SysFreeString`, `SysStringLen`,
`VariantInit`, `VariantClear` (frees owned BSTR/LPSTR/LPWSTR payloads),
`VariantChangeType` (real conversions between the integer, floating point,
BOOLEAN, BSTR and string types with `DISP_E_OVERFLOW`/`DISP_E_TYPEMISMATCH`
reporting), `IIDFromString`, `CoCreateInstance`/`CoGetClassObject` (class
registry; D3D11 device/context classes), `CoGetApartmentType`,
`CoSetProxyBlanket`, `ProgIDFromCLSID` (`HKCR\CLSID\{...}\ProgID` in the
sandboxed registry, `REGDB_E_CLASSNOTREG` otherwise), `Get/SetErrorInfo`
(per-thread `IErrorInfo` pointer), `PropVariantClear/Copy/ToString`, and the
SAFEARRAY core (`Create`, `Destroy`, `GetDim`, `GetLBound`, `GetUBound`,
`PtrOfIndex`, `PutElement`, `AccessData`, `UnaccessData`). Still missing:
`CoCreateFreeThreadedMarshaler`, `CoGetObjectContext`, `RoGetAgileReference`
and running `IErrorInfo` methods.
**imm32**: implemented as an inert IME - a context handle with no
composition state; `ImmGetConversionStatus` reports zeros, the composition
setters accept and discard their data, and `ImmGetIMEFileNameA` writes an
empty name. Every imm32 export imported by the reference games is mapped
(see §5.1). Real composition, candidate windows and conversion are not
modelled.
**hid**: implemented as one synthetic inert device - the HID interface
GUID, attributes, wide-string descriptors, a 0x100-byte preparsed block, a
64-byte `HIDP_CAPS` (keyboard usage, 8-byte reports), zero report
item/button/value counts and accepted `SetUsage*` calls. All 14 hid.dll
exports imported by the reference games are mapped. Real report parsing and
input delivery are not modelled.

## 6. Graphics

### 6.1 What NexArch has internally

- CPU software rasterizer and framebuffer (`graphics::rasterizer`, `gfx-raster`).
- D3D command translators for 9/10/11/12 (`OP_CLEAR`, `OP_DRAW_*`,
  `OP_PRESENT`, render target, textures, render state, shader, vertex/index
  buffers, viewport, scissor, blend, depth-stencil, sampler, ...).
- DXBC parsing/validation and translation to CPU shader execution (`shaders.rs`),
  plus a D3D9 SM2/SM3 path.
- OpenGL compatibility layer with ~205 entry points (immediate mode, shaders,
  buffers, VAOs, FBOs, textures, uniforms, draw calls).

### 6.2 What the games hit at the DLL boundary

| Entry point | Game | NexArch |
|---|---|---|
| `Direct3DCreate9` / `IDirect3D*9` | Hokage (SDL d3d9 renderer), VLC | exported: guest COM objects for `IDirect3D9`/`IDirect3DDevice9` and resources; device commands route into the D3D9 translator and `Present` drains to the surface |
| `D3D11CreateDevice`, `D3D11On12CreateDevice` | NTR Kazoku (static) | exported: returns device/context COM objects |
| `ID3D11Device`/`ID3D11DeviceContext` vtables | NTR Kazoku | guest vtables with per-arch pointer slots, dispatched through registered thunks; the device/context methods listed in §5.1 dispatch, the rest return `E_NOTIMPL` |
| `CreateDXGIFactory(1/2)`, `DXGIGetDebugInterface1` | NTR Kazoku, Hokage | `CreateDXGIFactory(1/2)` exported (factory COM object); debug interface not exported |
| `IDXGISwapChain`, `IDXGIAdapter`, `IDXGIDevice` | NTR Kazoku | modelled: factory `EnumAdapters(1)`, adapter `GetDesc`/`CheckInterfaceSupport`/`EnumOutputs`, DXGI device `GetAdapter`, swap-chain `GetBuffer`/`GetDesc`/`ResizeBuffers`/`GetDevice`/`GetParent`; `Present` flushes the frame |
| `D3D12CreateDevice`, `D3D12SerializeRootSignature`, `D3D12GetInterface` | NTR Kazoku (optional D3D12 path) | `D3D12CreateDevice` exported (device/queue/allocator/list COM objects recording into the D3D12 translator); `D3D12GetInterface` reports `CLASS_E_CLASSNOTAVAILABLE`; `D3D12SerializeRootSignature` fails with a diagnostic (no root-signature model) |
| `D3DCompile` / shader blob input | NTR Kazoku (Unity) | `D3DCompile`/`D3DCompile2` exported as an honest `E_FAIL` (no HLSL front end) with a diagnostic `ID3DBlob` and `last_error`; precompiled DXBC is validated by the DXBC translator and accepted by D3D9 shader creation |
| `wgl*` context functions | Cocos, Unity | yes |
| GL 1.x-4.x + extensions | Cocos | yes (large subset) |

The guest-facing Direct3D/DXGI COM surface now exists (DLL exports, COM
vtables, object handles, swapchain semantics, shader bytecode input —
§5.1/§6.2), so a game that creates a D3D device can initialise its
renderer. The remaining graphics gaps are execution depth rather than
surface: `D3DCompile` has no HLSL front end (honest `E_FAIL`), D3D12
command lists record but are not executed to the surface, render-to-texture
is size-matched RGBA8/BGRA8 copy-back on `Present`, stream-output executes
parsed geometry shaders (attribute passthrough otherwise), compute
dispatch executes the SM5 subset including typed UAVs and atomics, and
pixel-shader constant buffers feed the rasterizer as a tint (product of
the CB0 vec4s the bound PS reads) rather than full program execution.

## 7. Audio

- NexArch: `audio::WaveOut` implements a `waveOut`-compatible mixer/resampler
  (open/write/reset/pause/restart/close) over an `AudioSink`. The host playback
  sink is `audio::RingSink`, a bounded shared PCM queue implementing the
  pull-side `audio::Sink` trait (`drain`, `available`, `underruns`,
  `overruns`); `windows::winmm` writes guest playback into it and the host (or
  the Android bridge) drains it with `Winmm::drain_audio` / a cloned
  `Winmm::audio_sink` handle, while `Winmm::take_audio` remains for offline
  capture.
- Win32 exports registered: `waveOutOpen/Close/PrepareHeader/UnprepareHeader/
  Write/Reset/Pause/Restart/GetPosition/GetVolume/SetVolume/GetNumDevs/
  GetDevCapsW/GetID/GetErrorTextW/Message/Get/SetPlaybackRate/Get/SetPitch`
  (plus the `A` variants of the text/caps calls), `waveInOpen/Close/
  PrepareHeader/UnprepareHeader/AddBuffer/Start/Stop/Reset/GetPosition/
  GetNumDevs/GetDevCapsW/GetErrorTextW/Message`, `timeBeginPeriod`,
  `timeEndPeriod`, `timeSetEvent`, `timeKillEvent`, `timeGetTime`,
  `timeGetDevCaps`, `mciSendStringA/W`, `mciSendCommandA/W`,
  `mciGetErrorStringA/W`, `PlaySoundA/W`, `sndPlaySoundA/W`.
- `waveOut*` decodes PCM 8/16/24/32-bit and 32-bit float (including
  `WAVE_FORMAT_EXTENSIBLE`) into the mixer; per-device `WAVEHDR` bookkeeping
  honours `WHDR_PREPARED/DONE/INQUEUE`. `waveIn*` is a silent capture device
  that completes buffers with zeroed PCM.
- DirectSound (`windows/src/dsound.rs`): `DirectSoundCreate`/
  `DirectSoundCreate8` return guest `IDirectSound`/`IDirectSound8` COM objects
  (vtable thunks at the guest pointer width). `IDirectSoundBuffer`/
  `IDirectSoundBuffer8` expose Lock/Unlock, Play/Stop, SetCurrentPosition,
  GetStatus, Get/SetVolume, Get/SetPan, Get/SetFrequency, GetFormat/SetFormat
  and GetCurrentPosition over guest-backed buffer memory; locked spans are
  decoded and mixed into the same `RingSink` playback ring as winmm.
  Unsupported formats report `DSERR_BADFORMAT`, invalid calls the matching
  `DSERR_*` code.
- MCI supports `open`/`play`/`stop`/`pause`/`resume`/`close`/`status`/`seek`
  for WAV elements through both the string and command interfaces; other
  commands report `MCIERR_UNSUPPORTED_FUNCTION` or
  `MCIERR_UNRECOGNIZED_COMMAND` instead of claiming success.
- Multimedia timers fire event-object callbacks; callbacks that target guest
  code are queued (`Winmm::pending_callbacks`) because guest re-entry is owned
  by the session.
- OpenAL32 is shipped by the Cocos game, so its own imports matter rather than
  a NexArch OpenAL implementation.

## 8. Input

- NexArch: `input::InputState` models XInput gamepads (`xinput_get_state`,
  buttons, triggers, sticks, packet numbers), keyboard/mouse state.
- `windows::xinput` registers the `xinput1_3.dll`, `xinput1_4.dll` and
  `xinput9_1_0.dll` exports: `XInputGetState`, `XInputSetState`,
  `XInputGetCapabilities`, `XInputEnable`, `XInputGetBatteryInformation`,
  `XInputGetKeystroke` (plus `XInputGetDSoundAudioDeviceGuids` in 1_3).
  Slot 0 is the keyboard-backed pad; vibration requests are stored per slot;
  `dinput8` now provides system keyboard, mouse and gamepad COM devices over
  the same input state, with acquire/poll and `GetDeviceState` support.
- The `XINPUT_*` structures are pointer-free (16-byte `XINPUT_STATE`,
  20-byte `XINPUT_CAPABILITIES`, 4-byte `XINPUT_VIBRATION`, 8-byte
  `XINPUT_KEYSTROKE`, 2-byte `XINPUT_BATTERY_INFORMATION`), so the layout is
  identical for x86 and x64 guests.
- Games use XInput dynamically (SDL in Ren'Py, Unity Input System in NTR
  Kazoku), the shipped `xinput1_3.dll` in the Cocos game, SDL joystick/HID and
  `winmm` joystick.

## 9. Networking

`ws2_32` exports the startup/error/byte-order subset, socket lifecycle,
host-backed socket I/O and event selection: `WSAStartup`, `WSACleanup`,
`WSAGetLastError`, `WSASetLastError`, `__WSAFDIsSet`, `htons`, `htonl`,
`ntohs`, `ntohl`, `socket`, `closesocket`, `ioctlsocket`, `WSAIoctl`
(`FIONBIO`, `FIONREAD`, `FIOASYNC`), `select`, `WSACreateEvent`,
`WSACloseEvent`, `WSASetEvent`, `WSAResetEvent`, `WSAEventSelect`,
`WSAEnumNetworkEvents`, `WSAWaitForMultipleEvents`, `connect`, `send`,
`recv`, `WSASend`, `WSARecv`, `sendto`, `recvfrom`, `shutdown`, `bind`,
`listen`, `accept`, `setsockopt`, `getsockopt` (`SO_ERROR`, `SO_TYPE`,
`SO_LINGER`, `SO_RCVBUF`/`SO_SNDBUF`, `SO_REUSEADDR`, `SO_KEEPALIVE`,
`TCP_NODELAY`), `getpeername`, `getsockname`, `getaddrinfo`/`GetAddrInfoW`,
`freeaddrinfo`, `GetAddrInfoExW`, `FreeAddrInfoEx`/`FreeAddrInfoW`,
`getnameinfo`, `gethostname`, `gethostbyname`, `gethostbyaddr`,
`getprotobyname`, `getservbyname`, `getservbyport`, `inet_addr`
and `inet_ntoa`. The extended surface is also implemented: `WSASocketA`/`WSASocketW`,
`WSADuplicateSocketW` (same-process Wine-compatible protocol-info marker;
cross-process duplication returns `WSAEINVAL`), `WSASendTo`/`WSARecvFrom`,
`WSAAddressToStringA/W`, `WSAStringToAddressA/W`, `GetNameInfoW`, and
`inet_ntop`/`inet_pton`. The targeted `winsock_extended_surface` test passed
(1 passed, 0 failed), covering the same-process duplicate/reopen path and
null-buffer error handling.

Guest socket ids map to `windows::net::Socket` entries that own a real
non-blocking `std::net::TcpStream`, `TcpListener` or `UdpSocket` whenever the
host allows it, so loopback TCP and UDP traffic between guest sockets goes
through the host network stack, `select` polls real readiness (peek for
readable streams/datagrams, non-blocking accept for listeners), and
`WSAEventSelect` raises real `FD_*` masks (`FD_ACCEPT`, `FD_READ`,
`FD_WRITE`, `FD_CONNECT`, `FD_CLOSE`) that `WSAEnumNetworkEvents` reports and
clears. When a host socket cannot be created (address already in use,
unsupported family, ...) the socket keeps the in-memory loopback model, so
behaviour stays deterministic on constrained hosts.

Connections to loopback targets without a listener keep the offline
behaviour: `connect` reports success, sends are discarded and `recv`
reports an orderly shutdown, so offline code paths terminate instead of
waiting. Non-loopback outbound connections are not attempted (the null
transport is kept) because a blocking host connect would stall the
emulator; name resolution still uses the host resolver, falling back to
numeric literals and `localhost`. The emulator never blocks the host
thread: would-block calls return `WSAEWOULDBLOCK` and record scheduler
events/waits instead.

Each game imports ~53 symbols, including `WSAStartup`, `WSACleanup`, `socket`, `connect`, `bind`,
`listen`, `accept`, `send`, `recv`, `select`, `ioctlsocket`, `setsockopt`,
`getaddrinfo`, `WSAGetLastError`, `__WSAFDIsSet`, event-based
`WSAEventSelect`/`WSAWaitForMultipleEvents`. Even offline games often call
`WSAStartup` at boot, so a minimal stub (or full implementation) is needed.

## 10. COM, IME, shell and system services

- COM: `CoInitializeEx`, `CoCreateInstance`, `CoTaskMem*`, `StringFromGUID2`,
  `IIDFromString`, `ProgIDFromCLSID`, `PropVariant*`, `VariantChangeType`,
  `VariantClear`, per-thread `Get/SetErrorInfo`, `SafeArrayAccessData`, plus
  `oleaut32` SAFEARRAY/BSTR helpers. `RoGetAgileReference` and
  `CoCreateFreeThreadedMarshaler` remain unregistered (no agile/marshal
  object model).
- IME (`imm32`): an inert context for text-heavy visual-novel UIs; all
  imported exports are mapped.
- `version.dll`: `GetFileVersionInfoSize*`, `GetFileVersionInfo*` and
  `VerQueryValue*` are implemented against a complete synthetic
  `VS_VERSIONINFO` tree (fixed info 1.0.0.0, translation 0409/04B0 and a
  string table; `\StringFileInfo\040904B0\FileDescription` etc. resolve).
- `shell32`: `SHGetKnownFolderPath`, `ShellExecute*`/`ShellExecuteEx`,
  `CommandLineToArgvW`, sandboxed `SHFileOperationW`, drag/drop queries,
  `SHCreateDirectoryExW`, `SHGetFileInfoW`.
- `hid.dll`: one synthetic inert device for Unity's Input System.

## 11. Priority to get the three games running

Status as of 2026-12-11: items 1–7 are implemented at the export/surface
level (three-game literal coverage 99-100%, §4); the remaining work is
execution depth (D3D12 drain, full PS program execution, GS->rasterizer
feeding, render-to-texture formats, overlapped/async IO completion
semantics) and the documented inert approximations (menus, icons, IME
composition, C++ catch unwinding). The list
below is the ordered backlog as first written, annotated with what closed.

1. **CRT startup and C++ runtime** (blocking, partially landed -
   `_malloc_crt`/`_calloc_crt`, `_lock`/`_unlock`, `_onexit`/`__dllonexit`,
   `_encoded_null` and `_except_handler4_common` were added after the Cocos
   run stalled at 3,648 steps, then 37,200; after the stdcall-cleanup fix a
   60k-step budget run completes cleanly at 6,467,699 steps / 63,909 API
   calls with no fault): `initterm`, `_initterm`,
   `_initterm_e`, `_getmainargs`, `_initenv`, `_argv`, `_iob`, `_dllonexit`,
   `onexit`, `amsg_exit`, `lock`/`unlock`, `malloc_crt`/`calloc_crt`,
   `_crt_unhandled_exception`, `except_handler4_common`, `_clean_type_info_names`.
   The integer/string/file/time part of the CRT (`getenv`, `atoi`/`strtol`
   family, wide-string helpers, `rand`, `time64`/`gmtime64`/`mktime64`,
   `lseeki64`, filesystem wrappers) is now dispatched through
   `windows::crtextra` (§5.1). Since closed: the printf/scanf family
   (`crtprintf.rs`, full `__stdio_common_*` surface with x64 XMM variadic
   marshalling in the session `call_api`), the floating-point math
   functions (`crtmath.rs`, XMM0/ST0 returns), `qsort`/`bsearch` (session
   intercepts calling the guest comparator synchronously) and the
   `_iob`/`_argv`/`_environ` data symbols. Remaining CRT gaps are
   execution-depth items only: the private api-set aliases canonicalise
   onto the implemented handlers (`_o_*`, `_CI*`, `_libm_sse2_*`), the C++
   EH entry points (`__CxxFrameHandler3`, `_CxxThrowException`,
   `__CppXcptFilter`, `_setjmp3`) are registered stubs (setjmp-style
   capture works; C++ catch unwinding does not), and `_pipe` fails
   honestly (Win32 `CreatePipe` exists).
2. **kernel32 synchronization and SEH**: critical sections, SRW locks,
   condition variables and `EncodePointer`/`DecodePointer` are exported
   (§5.1); `SetUnhandledExceptionFilter` has a stored-filter model, and
   `RaiseException`, `RtlVirtualUnwind`, `RtlCaptureContext` and
   `RtlLookupFunctionEntry` are handled at the session layer
   (`RtlVirtualUnwind` unwinds a guest `CONTEXT` through the registered
   `.pdata`/`UNWIND_INFO` metadata).
3. **user32 windowing**: classes, `CreateWindowEx*`, the message queue,
   `DefWindowProc*`, `ShowWindow` and `GetSystemMetrics` are done, as are
   the GDI DC/bitmap/`CreateDIBSection`/`BitBlt` basics, window-procedure
   re-entry (`SendMessage`/`DispatchMessage`), real `WM_TIMER` delivery,
   `DialogBoxParamA/W` modal dialogs with message pumping, `FindWindow(Ex)`,
   `EqualRect`, cursor create/destroy, raw input and host-input ->
   `WM_*` routing. Remaining: menus are inert (no item model), real font
   outlines/`GetObject` queries, and IME composition state.
4. **Direct3D 11 + DXGI device/COM surface** for Unity (and D3D9 for Ren'Py's
   SDL renderer): device/context/factory/adapter/DXGI-device/swap-chain COM
   objects exist with thunked, per-arch vtables; the device creates
   buffers, textures, views, shaders, input layouts, state objects and
   queries; the context binds the pipeline (VS/PS/GS), forwards viewports and
   scissor rects (with a full-surface reset before every draw), answers query
   `GetData`, and queues a complete D3D11 token stream per draw (including
   inline vertex data), which `Present` drains into the D3D11 translator and
   executes on the graphics device; guest textures are mirrored into the
   engine texture arena and constant buffers into the managed resource store.
   Since closed: instanced and indirect draws, deferred contexts
   (`CreateDeferredContext`/`FinishCommandList`/`ExecuteCommandList`),
   texture copies/resolve/`GenerateMips`, UAV clears, the context getters,
   HS/DS/CS recording, `CreateTexture1D/3D`, predicate/counter creation,
   stream-output capture with parsed-geometry-shader execution, typed-UAV
   and atomic compute ops, and shared resources. Remaining work: the CPU
   shader path evaluates constant buffers only in part (VS CBs in the token
   path; PS CB0 as a rasterizer tint), GS output does not yet feed the
   rasterizer vertex path, and render-to-texture (drawing into a guest render
   target rather than the presented surface) is limited to size-matched
   RGBA8/BGRA8 copy-back on `Present`. `OpenSharedResource` and honest
   `CheckCounter*`/`CheckFeatureSupport` answers remain.
5. **waveOut / XInput / winmm exports** - done: `windows::winmm` and
   `windows::xinput` register the export surface on top of the `audio::WaveOut`
   mixer and `input::InputState` (see §7 and §8).
6. **ws2_32**: `WSAStartup`, the error/byte-order surface, socket
   lifecycle, host-backed TCP/UDP I/O, `select`, event selection
   (`WSAEventSelect`/`WSAEnumNetworkEvents`/`WSAWaitForMultipleEvents`),
   address/name helpers (`getaddrinfo`/`GetAddrInfoExW`/`getnameinfo`/
   `gethostbyname`/`gethostbyaddr`/`inet_addr`/`inet_ntoa`) and the
   connect/send/recv surface are done; non-loopback outbound connects (the
   offline null transport is kept), overlapped/asynchronous WSA and
   blocking-socket parking remain.
7. **COM, IME, shell, version, HID, crypto** in the order each game touches
   them. COM is now broad (apartment init, GUIDs, task allocator, BSTR,
   VARIANT conversions/clear, PROPVARIANT ownership, SAFEARRAY including
   `AccessData`, per-thread error info, `ProgIDFromCLSID`,
   `CoCreateInstance`/`CoGetClassObject`); the inert IME surface and HID
   device cover every imported export; shell basics (folder paths, inert
   `ShellExecute(Ex)`, sandboxed `SHFileOperationW`, drag/drop queries,
   `SHGetFileInfoW`), version string tables, CryptoAPI provider/SHA-1/MD5
   hashing, the advapi32 security/event-log tail, bcrypt AES and Crypt32
   certificate parsing/contexts are done. Remaining: real icon extraction,
   dropped-file delivery, `IErrorInfo` method execution and the marshaler/
   agile-reference objects.

## 12. Caveats

- Import counts are static. A symbol being missing does not prove it is called,
  and a symbol being present does not prove its implementation is complete.
- Many imports come from third-party DLLs shipped with the games (VLC plugins,
  libcrypto, Mono, UnityPlayer), which is appropriate: those are exactly the
  code NexArch will execute.
- Unity's D3D and XInput use is mostly dynamic (`LoadLibrary` +
  `GetProcAddress`), so the real API demand is larger than the import tables.
- The Win32 export count includes A/W aliases; the number of distinct
  implementations is smaller, and counts drift as surfaces land — re-measure
  with the method in §1/App. C of the Ren'Py mapping before trusting them.
