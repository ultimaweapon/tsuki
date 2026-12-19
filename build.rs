fn main() {
    println!("cargo::rustc-check-cfg=cfg(unstable_feature)");

    if rustversion::cfg!(nightly) {
        println!("cargo::rustc-cfg=unstable_feature");
    }
}
