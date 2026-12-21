fn main() {
    println!("cargo:rerun-if-changed=src/embeddings/ort_compat.cpp");
    #[cfg(feature = "local-embeddings")]
    if matches!(
        std::env::var("TARGET").as_deref(),
        Ok("x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu")
    ) {
        cc::Build::new()
            .cpp(true)
            .std("c++14")
            .file("src/embeddings/ort_compat.cpp")
            // The references come from ort-sys, later in the link order.
            .link_lib_modifier("+whole-archive")
            .compile("makakoo_ort_compat");
    }
}
