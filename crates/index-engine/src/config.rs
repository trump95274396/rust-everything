use crate::util::{atomic_write_file, escape_ini_val, unescape_ini_val};
use std::path::{Path, PathBuf};

/// Saved user bookmark matching Voidtools Everything Bookmarks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub name: String,
    pub query: String,
    pub filter_id: u8,
    pub sort_col: u8,
    pub sort_desc: bool,
}

/// Persistent INI-style user configuration stored in `%APPDATA%\rust-everything\config.ini`.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub dark_mode: Option<bool>,
    pub pinyin_enabled: bool,
    pub show_preview: bool,
    pub preview_width: i32,
    pub thumbnail_view: bool,
    pub minimize_to_tray: bool,
    pub start_with_windows: bool,
    /// Bitmask of visible extra columns: bit 0=Ext, bit 1=DateCreated, bit 2=Attributes.
    pub extra_columns_mask: u8,
    pub http_url: String,
    pub excluded_fragments: Vec<String>,
    pub watched_folders: Vec<String>,
    pub efu_files: Vec<String>,
    pub search_history: Vec<String>,
    pub bookmarks: Vec<Bookmark>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dark_mode: None,
            pinyin_enabled: true,
            show_preview: false,
            preview_width: 340,
            thumbnail_view: false,
            minimize_to_tray: true,
            start_with_windows: false,
            extra_columns_mask: 0,
            http_url: "http://127.0.0.1:8080/".to_string(),
            excluded_fragments: Vec::new(),
            watched_folders: Vec::new(),
            efu_files: Vec::new(),
            search_history: Vec::new(),
            bookmarks: vec![
                Bookmark {
                    name: "最近 7 天修改的文档".into(),
                    query: "dm:last7days".into(),
                    filter_id: 3, // Document
                    sort_col: 3,  // DateModified
                    sort_desc: true,
                },
                Bookmark {
                    name: "大文件 (>100MB)".into(),
                    query: "file: size:>100mb".into(),
                    filter_id: 0,
                    sort_col: 2, // Size
                    sort_desc: true,
                },
                Bookmark {
                    name: "空目录清理".into(),
                    query: "empty:".into(),
                    filter_id: 0,
                    sort_col: 0,
                    sort_desc: false,
                },
            ],
        }
    }
}

impl AppConfig {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("rust-everything").join("config.ini")
    }

    pub fn load_default() -> Self {
        Self::load(&Self::default_path())
    }

    pub fn load(path: &Path) -> Self {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cfg = Self::default();
        let mut loaded_bookmarks = Vec::new();
        let mut has_bookmarks_key = false;

        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            match k {
                "dark_mode" => {
                    cfg.dark_mode = match v {
                        "1" | "true" => Some(true),
                        "0" | "false" => Some(false),
                        _ => None,
                    };
                }
                "pinyin_enabled" => cfg.pinyin_enabled = v == "1" || v == "true",
                "show_preview" => cfg.show_preview = v == "1" || v == "true",
                "preview_width" => {
                    if let Ok(w) = v.parse::<i32>() {
                        cfg.preview_width = w.clamp(200, 900);
                    }
                }
                "thumbnail_view" => cfg.thumbnail_view = v == "1" || v == "true",
                "minimize_to_tray" => cfg.minimize_to_tray = v == "1" || v == "true",
                "start_with_windows" => cfg.start_with_windows = v == "1" || v == "true",
                "extra_columns_mask" => {
                    if let Ok(m) = v.parse::<u8>() {
                        cfg.extra_columns_mask = m;
                    }
                }
                "http_url" if !v.is_empty() => cfg.http_url = unescape_ini_val(v),
                "excluded_fragments" => {
                    cfg.excluded_fragments = split_semi_escaped(v);
                }
                "watched_folders" => {
                    cfg.watched_folders = split_semi_escaped(v);
                }
                "efu_files" => {
                    cfg.efu_files = split_semi_escaped(v);
                }
                "history" if !v.is_empty() => {
                    if cfg.search_history.len() < 50 {
                        cfg.search_history.push(unescape_ini_val(v));
                    }
                }
                "bookmarks_customized" => {
                    if v == "1" || v == "true" {
                        has_bookmarks_key = true;
                    }
                }
                "bookmark" => {
                    has_bookmarks_key = true;
                    if v.is_empty() {
                        continue;
                    }
                    let parts: Vec<&str> = v.split('|').collect();
                    if parts.len() >= 5 {
                        loaded_bookmarks.push(Bookmark {
                            name: unescape_ini_val(parts[0]),
                            query: unescape_ini_val(parts[1]),
                            filter_id: parts[2].parse().unwrap_or(0),
                            sort_col: parts[3].parse().unwrap_or(0),
                            sort_desc: parts[4] == "1",
                        });
                    }
                }
                _ => {}
            }
        }
        if has_bookmarks_key {
            cfg.bookmarks = loaded_bookmarks;
        }
        cfg
    }

    pub fn save_default(&self) -> std::io::Result<()> {
        self.save(&Self::default_path())
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = String::with_capacity(1024);
        out.push_str("# rust-everything configuration\n");
        out.push_str(&format!(
            "dark_mode={}\n",
            match self.dark_mode {
                Some(true) => "1",
                Some(false) => "0",
                None => "auto",
            }
        ));
        out.push_str(&format!(
            "pinyin_enabled={}\n",
            u8::from(self.pinyin_enabled)
        ));
        out.push_str(&format!("show_preview={}\n", u8::from(self.show_preview)));
        out.push_str(&format!("preview_width={}\n", self.preview_width));
        out.push_str(&format!(
            "thumbnail_view={}\n",
            u8::from(self.thumbnail_view)
        ));
        out.push_str(&format!(
            "minimize_to_tray={}\n",
            u8::from(self.minimize_to_tray)
        ));
        out.push_str(&format!(
            "start_with_windows={}\n",
            u8::from(self.start_with_windows)
        ));
        out.push_str(&format!("extra_columns_mask={}\n", self.extra_columns_mask));
        out.push_str(&format!("http_url={}\n", escape_ini_val(&self.http_url)));
        out.push_str(&format!(
            "excluded_fragments={}\n",
            join_semi_escaped(&self.excluded_fragments)
        ));
        out.push_str(&format!(
            "watched_folders={}\n",
            join_semi_escaped(&self.watched_folders)
        ));
        out.push_str(&format!(
            "efu_files={}\n",
            join_semi_escaped(&self.efu_files)
        ));
        for h in &self.search_history {
            let clean = escape_ini_val(h);
            if !clean.is_empty() {
                out.push_str(&format!("history={clean}\n"));
            }
        }
        // Always mark bookmarks as customized so deleting all bookmarks persists an empty list
        // instead of resurrecting the 3 defaults on next load.
        out.push_str("bookmarks_customized=1\n");
        for b in &self.bookmarks {
            out.push_str(&format!(
                "bookmark={}|{}|{}|{}|{}\n",
                escape_ini_val(&b.name),
                escape_ini_val(&b.query),
                b.filter_id,
                b.sort_col,
                u8::from(b.sort_desc)
            ));
        }

        atomic_write_file(path, out.as_bytes())
    }

    pub fn push_history(&mut self, query: &str) {
        let q = query.trim();
        if q.len() < 2 {
            return;
        }
        self.search_history.retain(|h| !h.eq_ignore_ascii_case(q));
        self.search_history.insert(0, q.to_string());
        self.search_history.truncate(40);
    }
}

fn join_semi_escaped(items: &[String]) -> String {
    items
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| escape_ini_val(s))
        .collect::<Vec<_>>()
        .join(";")
}

fn split_semi_escaped(v: &str) -> Vec<String> {
    v.split(';')
        .map(|s| unescape_ini_val(s.trim()))
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_roundtrip() {
        let path = std::env::temp_dir().join(format!("re-cfg-{}.ini", std::process::id()));
        let mut cfg = AppConfig {
            dark_mode: Some(true),
            show_preview: true,
            preview_width: 420,
            excluded_fragments: vec![r"\node_modules\".into(), r"\.git\".into()],
            ..Default::default()
        };
        cfg.push_history("ext:rs !target");
        cfg.save(&path).unwrap();

        let loaded = AppConfig::load(&path);
        assert_eq!(loaded.dark_mode, Some(true));
        assert!(loaded.show_preview);
        assert_eq!(loaded.preview_width, 420);
        assert_eq!(loaded.excluded_fragments.len(), 2);
        assert_eq!(loaded.search_history, vec!["ext:rs !target"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_config_pipe_semicolon_newlines_and_empty_bookmarks_roundtrip() {
        let dir = std::env::temp_dir().join(format!("re-cfg-adv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.ini");

        let cfg = AppConfig {
            http_url: "http://127.0.0.1:8080/a%20b?x=1;y=2".into(),
            excluded_fragments: vec![r"C:\dir;semi\sub".into(), r"C:\100% legit\".into()],
            watched_folders: vec![r"D:\work;2026\proj".into()],
            efu_files: vec![r"E:\lists\a;b.efu".into()],
            search_history: vec!["ext:png | ext:jpg".into()],
            bookmarks: vec![Bookmark {
                name: "Images | Photos".into(),
                query: "ext:png | ext:jpg\n!thumb".into(),
                filter_id: 6,
                sort_col: 2,
                sort_desc: true,
            }],
            ..Default::default()
        };
        cfg.save(&path).unwrap();

        let loaded = AppConfig::load(&path);
        assert_eq!(loaded.http_url, cfg.http_url);
        assert_eq!(loaded.excluded_fragments, cfg.excluded_fragments);
        assert_eq!(loaded.watched_folders, cfg.watched_folders);
        assert_eq!(loaded.efu_files, cfg.efu_files);
        assert_eq!(loaded.search_history, cfg.search_history);
        assert_eq!(loaded.bookmarks, cfg.bookmarks);

        // Deleting all bookmarks and saving must persist empty list (not resurrect defaults).
        let mut empty_bm = loaded;
        empty_bm.bookmarks.clear();
        empty_bm.save(&path).unwrap();
        let reloaded = AppConfig::load(&path);
        assert!(reloaded.bookmarks.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
