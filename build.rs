// Commit shown in the GUI; empty when built outside git (e.g. a Flatpak source tarball).
fn main() {
    println!("cargo:rerun-if-changed=.git/logs/HEAD");
    let hash = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty", "--exclude=*"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=PLIMSOLL_COMMIT={hash}");
}
