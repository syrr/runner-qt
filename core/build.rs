fn main() {
    #[cfg(windows)]
    {
        let source = "src/bin/runner-term/snapshot.c";
        let headers = "../vendor/libghostty-vt/include";
        let lib = "../build/ghostty-vt/lib";
        println!("cargo:rerun-if-changed={source}");
        println!("cargo:rerun-if-changed={headers}");
        println!("cargo:rerun-if-changed={lib}/ghostty-vt-static.lib");
        cc::Build::new()
            .cargo_metadata(false)
            .include(headers)
            .define("GHOSTTY_STATIC", None)
            .file(source)
            .compile("runner_snapshot");
        println!("cargo:rustc-link-search=native={}", std::env::var("OUT_DIR").unwrap());
        println!("cargo:rustc-link-search=native={}/{}", env!("CARGO_MANIFEST_DIR"), lib);
    }
}
