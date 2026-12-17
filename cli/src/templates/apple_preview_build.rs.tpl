//! Configures `@loader_path` rpath for staged Apple preview libraries without
//! changing dependency fingerprints.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::{{ link_arg_directive }}=-Wl,-rpath,@loader_path");
}
