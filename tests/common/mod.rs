use std::path::{Path, PathBuf};

pub struct TempHome(PathBuf);
impl TempHome {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn aged_cargo_project(root: &Path, name: &str) -> PathBuf {
    let app = root.join(name);
    std::fs::create_dir_all(app.join("target/debug")).unwrap();
    std::fs::write(app.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\n")).unwrap();
    std::fs::write(app.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 60);
    for path in [app.join("target/debug/big"), app.join("target/debug"), app.join("target")] {
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old).set_accessed(old))
            .unwrap();
    }
    app
}
