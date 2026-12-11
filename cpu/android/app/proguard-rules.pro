# NexArch Shell R8 rules (plan §18.4).
# JNI entry points are invoked by name from native code; the whole
# bridge surface lives behind the single NexBridge facade so these
# keeps cover every native method.
-keepclassmembers class dev.nexarch.bridge.NexBridge {
    <methods>;
}
-keep class dev.nexarch.bridge.NexBridge { <init>(...); }

# Room-generated code is referenced reflectively.
-keep class androidx.room.** { *; }
-dontwarn androidx.room.paging.**
