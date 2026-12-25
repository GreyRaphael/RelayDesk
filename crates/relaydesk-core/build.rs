fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        // OpenH264 compiles C++ sources with `CXXSTDLIB_*=c++_static` (see `.cargo/config.toml`)
        // so the packaged Android APK has a single self-contained `libnsh.so` without depending on
        // an unbundled `libc++_shared.so`. Android NDK r27 keeps C++ ABI/RTTI symbols
        // (`__gxx_personality_v0`, `__cxa_begin_catch`, typeinfo vtables) in `libc++abi.a`.
        println!("cargo:rustc-link-lib=c++abi");
    }
}
