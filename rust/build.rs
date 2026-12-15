use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CAREER_OPS_GIT_SHA");
    println!("cargo:rerun-if-changed=.git/HEAD");

    let configured = std::env::var("CAREER_OPS_GIT_SHA").ok();
    let sha = configured
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let output = Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let value = String::from_utf8(output.stdout).ok()?;
            let value = value.trim().to_owned();
            (!value.is_empty()).then_some(value)
        })
        .unwrap_or_default();

    println!("cargo:rustc-env=CAREER_OPS_GIT_SHA={sha}");
}
