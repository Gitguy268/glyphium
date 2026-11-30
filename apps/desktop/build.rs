// With the assist-omni feature, put OMNI_LIB_DIR (where libomni is) on the app's rpath so it
// starts without DYLD_LIBRARY_PATH. Installed copies of libomni in /usr/local/lib or Homebrew
// are found anyway.
fn main() {
    println!("cargo:rerun-if-env-changed=OMNI_LIB_DIR");
    if std::env::var_os("CARGO_FEATURE_ASSIST_OMNI").is_some()
        && let Ok(dir) = std::env::var("OMNI_LIB_DIR")
    {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
    }
}
