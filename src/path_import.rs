use std::{
    env,
    path::{Path, PathBuf},
};

pub(super) fn clipboard_paths(text: &str) -> (Vec<PathBuf>, usize) {
    let mut paths = Vec::new();
    let mut unrecognized = 0;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match parse_local_path(line) {
            Some(path) => paths.push(path),
            None => unrecognized += 1,
        }
    }
    (paths, unrecognized)
}

fn parse_local_path(text: &str) -> Option<PathBuf> {
    // Explorer's "Copy as path" wraps paths in double quotes.
    let text = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .or_else(|| {
            text.strip_prefix('\'')
                .and_then(|text| text.strip_suffix('\''))
        })
        .unwrap_or(text);
    if text.contains('\0') {
        return None;
    }

    if text
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
    {
        let url = url::Url::parse(text).ok()?;
        if url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        return url.to_file_path().ok();
    }

    if let Ok(suffix) = Path::new(text).strip_prefix("~") {
        return env::home_dir().map(|home| home.join(suffix));
    }

    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn parses_unix_paths_and_file_urls_with_spaces_and_unicode() {
        let clipboard =
            "\"/Users/alex/图片 项目\"\r\n'/home/alex/photos, drafts'\n\nfile:///tmp/Photo%20Set\n";
        let (paths, invalid) = clipboard_paths(clipboard);
        assert_eq!(
            paths,
            [
                PathBuf::from("/Users/alex/图片 项目"),
                PathBuf::from("/home/alex/photos, drafts"),
                PathBuf::from("/tmp/Photo Set"),
            ],
        );
        assert_eq!(invalid, 0);
    }

    #[cfg(windows)]
    #[test]
    fn parses_quoted_drive_paths_unc_paths_and_file_urls() {
        let clipboard =
            "\"C:\\Picture Sets\\图片\"\r\n\\\\server\\photos\\batch\nfile:///D:/Photo%20Set\n";
        let (paths, invalid) = clipboard_paths(clipboard);
        assert_eq!(
            paths,
            [
                PathBuf::from(r"C:\Picture Sets\图片"),
                PathBuf::from(r"\\server\photos\batch"),
                PathBuf::from(r"D:\Photo Set"),
            ],
        );
        assert_eq!(invalid, 0);
    }

    #[test]
    fn keeps_valid_paths_when_other_lines_cannot_be_imported() {
        let clipboard = "~/Pictures\nhttps://example.com/photo.png\njust text\nbad\0path\n";
        let (paths, invalid) = clipboard_paths(clipboard);
        assert_eq!(paths, [env::home_dir().unwrap().join("Pictures")]);
        assert_eq!(invalid, 3);
    }
}
