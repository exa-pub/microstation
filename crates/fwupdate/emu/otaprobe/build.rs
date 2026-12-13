fn main() {
    for (var, default) in [("PROBE_VERSION", "1.0.0"), ("PROBE_BEHAVIOUR", "good")] {
        println!("cargo:rerun-if-env-changed={var}");
        println!(
            "cargo:rustc-env={var}={}",
            std::env::var(var).unwrap_or_else(|_| default.into())
        );
    }
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}
