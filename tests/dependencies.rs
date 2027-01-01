//! gila runs with your own access and carries no confinement backend (#105).
//! The newt helpers it starts are separate programs that bring their own.

use std::process::Command;

#[test]
fn gila_does_not_build_agent_bridle() {
    let tree = Command::new(env!("CARGO"))
        .args(["tree", "--color", "never", "--prefix", "none"])
        .args(["--edges", "normal,build", "--target", "all"])
        .args(["--all-features", "--format", "{p}"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        tree.status.success(),
        "{}",
        String::from_utf8_lossy(&tree.stderr)
    );
    let tree = String::from_utf8(tree.stdout).unwrap();
    let mut bridle: Vec<&str> = tree
        .lines()
        .filter_map(|line| line.split(' ').next())
        .filter(|name| name.starts_with("agent-bridle"))
        .collect();
    bridle.sort_unstable();
    bridle.dedup();
    // newt keeps this small crate in every build: it stops child programs from
    // inheriting open files. Finding it also shows that the search works.
    assert_eq!(bridle, ["agent-bridle-fdguard"]);
}
