fn main() {
    // `intel_tex_2` compiles a C++ file (`ispc_texcomp_astc.cpp`) without
    // emitting `stdc++`; link it explicitly on Linux so mold/lld resolve
    // `__gxx_personality_v0`.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=stdc++");
    }
}
