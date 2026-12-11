# Android integration

The Kotlin shell in `cpu/android/` uses `SurfaceView` and a native render
thread. `crates/android-bridge` owns the native session lifecycle:

- `nativeCreate` creates a session bound to the `ANativeWindow` surface;
- `nativeFrame` is driven by `Choreographer`, runs one guest/frame step and
  posts the finished CPU framebuffer;
- `nativeTouch` feeds pointer events into the input compatibility layer;
- `nativePause`/`nativeResume` control the loop; `nativeDestroy` stops and
  joins the render thread before returning so surface teardown cannot race a
  locked buffer.

Full APK assembly is performed in GitHub Actions only.
