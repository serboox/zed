use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use ruff_db::vendored::{VendoredPath, VendoredPathBuf};

/// Writes a stub `ty` carries inside the binary to a file a reader can be sent
/// to, and says where that is.
///
/// The text decides whether the file already there will do, so that a newer
/// editor replaces what an older one wrote.
pub(crate) fn written_out(under: &Path, stub: &VendoredPath, text: &str) -> Result<PathBuf> {
    let path = under.join(stub.as_std_path());
    if std::fs::read_to_string(&path).is_ok_and(|already| already == text) {
        return Ok(path);
    }
    let (Some(directory), Some(name)) = (path.parent(), stub.file_name()) else {
        anyhow::bail!("{stub} is no file");
    };
    std::fs::create_dir_all(directory)
        .with_context(|| format!("making {}", directory.display()))?;

    // Another window may be reading or writing the same stub, so it appears
    // whole or not at all.
    let partial = directory.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&partial, text).with_context(|| format!("writing {}", partial.display()))?;
    let mut permissions = std::fs::metadata(&partial)?.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&partial, permissions)?;
    std::fs::rename(&partial, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Which stub of `ty` the file at `path` is a copy of.
pub(crate) fn stub_at(under: &Path, path: &Path) -> Option<VendoredPathBuf> {
    let inside = path.strip_prefix(under).ok()?.to_str()?;
    Some(VendoredPathBuf::from(inside.replace('\\', "/").as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stub_is_written_once_and_replaced_when_it_says_something_else() {
        let under = tempfile::tempdir().expect("a directory");
        let stub = VendoredPath::new("stdlib/json/__init__.pyi");

        let path = written_out(under.path(), stub, "one\n").expect("the stub is written");
        assert_eq!(path, under.path().join("stdlib/json/__init__.pyi"));
        let is_read_only = |path: &Path| {
            std::fs::metadata(path)
                .expect("the stub is there")
                .permissions()
                .readonly()
        };
        assert!(is_read_only(&path));

        written_out(under.path(), stub, "two\n").expect("the stub is replaced");
        assert_eq!(
            std::fs::read_to_string(&path).expect("the stub is read"),
            "two\n"
        );
        assert!(is_read_only(&path));
        let beside = std::fs::read_dir(path.parent().expect("a directory"))
            .expect("the directory is read")
            .count();
        assert_eq!(beside, 1, "nothing half written is left");
    }

    #[test]
    fn a_copy_leads_back_to_its_stub_and_no_other_file_does() {
        let under = Path::new("/cache/python_stubs");
        assert_eq!(
            stub_at(under, Path::new("/cache/python_stubs/stdlib/builtins.pyi")),
            Some(VendoredPathBuf::from("stdlib/builtins.pyi"))
        );
        assert_eq!(stub_at(under, Path::new("/work/stdlib/builtins.pyi")), None);
    }
}
