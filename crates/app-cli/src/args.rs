use index_engine::{BuiltInFilter, DupeMode, MatchFlags, QuerySpec, strip_verbatim_prefix};
use std::path::{Path, PathBuf};

pub const DEFAULT_QUERY_LIMIT: u32 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceQueryArgs {
    pub sort_col: index_engine::SortColumn,
    pub sort_desc: bool,
    pub limit: Option<u32>,
    pub offset: u32,
    pub count_only: bool,
    pub pinyin_enabled: bool,
    pub details: bool,
    pub spec: QuerySpec,
    pub export_path: Option<PathBuf>,
    pub etp_addr: Option<String>,
    pub etp_auth: Option<(String, String)>,
}

/// Validates and resolves path arguments (`es efu <file>`, `es remove-folder <dir>`,
/// `es unload-efu <file>`) to an absolute path without Win32 verbatim prefixes so
/// `everything-svc` (whose CWD is `C:\Windows\System32`) locates the exact target.
pub fn resolve_single_path_arg(args: &[String], usage: &str) -> Result<String, String> {
    if args.len() != 1 {
        return Err(usage.into());
    }
    let raw = Path::new(&args[0]);
    if let Ok(canon) = std::fs::canonicalize(raw) {
        let s = canon.to_string_lossy();
        return Ok(strip_verbatim_prefix(&s).into_owned());
    }
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(raw)
    };
    let s = abs.to_string_lossy();
    Ok(strip_verbatim_prefix(&s).into_owned())
}

pub fn parse_dupe_mode(s: &str) -> Option<DupeMode> {
    match s.to_ascii_lowercase().as_str() {
        "none" | "off" => Some(DupeMode::None),
        "name" | "dupe" => Some(DupeMode::Name),
        "size" | "sizedupe" => Some(DupeMode::Size),
        "dm" | "date" | "dmdupe" => Some(DupeMode::DateModified),
        _ => None,
    }
}

pub fn format_query_spec_for_text_protocol(spec: &QuerySpec) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    let fp = spec.filter.query_prefix();
    if !fp.is_empty() {
        parts.push(fp.to_string());
    }
    match spec.dupe_mode {
        DupeMode::None => {}
        DupeMode::Name => parts.push("dupe:".to_string()),
        DupeMode::Size => parts.push("sizedupe:".to_string()),
        DupeMode::DateModified => parts.push("dmdupe:".to_string()),
    }
    let q = spec.text.trim();
    if !q.is_empty() {
        if parts.is_empty() {
            parts.push(q.to_string());
        } else {
            parts.push(format!("({q})"));
        }
    }
    let base = parts.join(" ");
    let mut mods: Vec<&str> = Vec::new();
    if spec.flags.case_sensitive {
        mods.push("case:");
    }
    if spec.flags.whole_word {
        mods.push("ww:");
    }
    if spec.flags.match_path {
        mods.push("path:");
    }
    if spec.flags.is_regex {
        return if base.is_empty() {
            String::new()
        } else if mods.is_empty() {
            format!("regex:{base}")
        } else {
            format!("{} regex:{base}", mods.join(" "))
        };
    }
    if mods.is_empty() {
        base
    } else if base.is_empty() {
        mods.join(" ")
    } else {
        format!("{} ({base})", mods.join(" "))
    }
}

pub fn parse_service_query_args(args: &[String]) -> Result<ServiceQueryArgs, String> {
    let mut sort_col = index_engine::SortColumn::Name;
    let mut sort_desc = false;
    let mut explicit_limit: Option<u32> = None;
    let mut offset: u32 = 0;
    let mut count_only = false;
    let mut pinyin_enabled = true;
    let mut details = false;
    let mut filter = BuiltInFilter::All;
    let mut dupe_mode = DupeMode::None;
    let mut flags = MatchFlags::default();
    let mut export_path: Option<PathBuf> = None;
    let mut etp_addr: Option<String> = None;
    let mut etp_auth: Option<(String, String)> = None;
    let mut terms: Vec<String> = Vec::new();
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if end_of_opts {
            terms.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                end_of_opts = true;
            }
            "--sort" | "-s" => {
                i += 1;
                let s = args
                    .get(i)
                    .ok_or("--sort requires name|path|size|dm|dc|ext|attrib")?;
                sort_col = index_engine::SortColumn::parse_str(s).ok_or("invalid --sort column")?;
            }
            "--filter" | "-f" => {
                i += 1;
                let s = args
                    .get(i)
                    .ok_or("--filter requires all|audio|zip|doc|exe|folder|pic|video")?;
                filter = BuiltInFilter::from_key(s).ok_or("invalid --filter")?;
            }
            "--dupe" => {
                i += 1;
                let s = args.get(i).ok_or("--dupe requires name|size|dm|none")?;
                dupe_mode = parse_dupe_mode(s).ok_or("invalid --dupe mode")?;
            }
            "--case" | "-i" => flags.case_sensitive = true,
            "--ww" | "--whole-word" => flags.whole_word = true,
            "--path" => flags.match_path = true,
            "--regex" | "-r" => flags.is_regex = true,
            "--desc" => sort_desc = true,
            "--limit" | "-n" => {
                i += 1;
                let val: u32 = args
                    .get(i)
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "invalid --limit")?;
                explicit_limit = Some(val);
            }
            "--offset" => {
                i += 1;
                offset = args
                    .get(i)
                    .ok_or("--offset requires a number")?
                    .parse()
                    .map_err(|_| "invalid --offset")?;
            }
            "--export" | "-o" => {
                i += 1;
                export_path = Some(PathBuf::from(
                    args.get(i).ok_or("--export requires an output file path")?,
                ));
            }
            "--etp" => {
                i += 1;
                etp_addr = Some(args.get(i).ok_or("--etp requires host:port")?.clone());
            }
            "--etp-auth" => {
                i += 1;
                let pair = args.get(i).ok_or("--etp-auth requires user:pass")?;
                let (u, p) = pair.split_once(':').ok_or("--etp-auth expects user:pass")?;
                etp_auth = Some((u.to_string(), p.to_string()));
            }
            "--count" | "-c" => count_only = true,
            "--no-pinyin" => pinyin_enabled = false,
            "--details" | "-v" => details = true,
            other => terms.push(other.to_string()),
        }
        i += 1;
    }

    let limit = if count_only {
        Some(0)
    } else {
        match explicit_limit {
            Some(n) => Some(n),
            None if export_path.is_some() => None,
            None => Some(DEFAULT_QUERY_LIMIT),
        }
    };

    Ok(ServiceQueryArgs {
        sort_col,
        sort_desc,
        limit,
        offset,
        count_only,
        pinyin_enabled,
        details,
        spec: QuerySpec {
            text: terms.join(" "),
            filter,
            dupe_mode,
            flags,
        },
        export_path,
        etp_addr,
        etp_auth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_parse_service_query_args_structured_spec_and_double_dash() {
        let parsed = parse_service_query_args(&sv(&[
            "--filter", "doc", "--dupe", "size", "--case", "--ww", "--path", "--regex", "--", "-v",
            "|", "--sort",
        ]))
        .expect("parse");
        assert!(!parsed.details, "-- must stop flag parsing");
        assert_eq!(parsed.spec.text, "-v | --sort");
        assert_eq!(parsed.spec.filter, BuiltInFilter::Document);
        assert_eq!(parsed.spec.dupe_mode, DupeMode::Size);
        assert!(parsed.spec.flags.case_sensitive);
        assert!(parsed.spec.flags.whole_word);
        assert!(parsed.spec.flags.match_path);
        assert!(parsed.spec.flags.is_regex);

        // --export without -n should stream unlimited results (limit == None).
        let exp = parse_service_query_args(&sv(&["--export", "out.csv", "foo"])).expect("export");
        assert_eq!(exp.limit, None);

        let exp_etp =
            parse_service_query_args(&sv(&["--etp", "127.0.0.1:2121", "--export", "out.efu"]))
                .expect("etp export");
        assert_eq!(exp_etp.limit, None);

        // Explicit -n overrides export default.
        let exp_explicit =
            parse_service_query_args(&sv(&["--export", "out.txt", "-n", "12"])).expect("explicit");
        assert_eq!(exp_explicit.limit, Some(12));

        // -c / --count requests count-only query (limit == Some(0)).
        let cnt = parse_service_query_args(&sv(&["-c", "foo"])).expect("count");
        assert!(cnt.count_only);
        assert_eq!(cnt.limit, Some(0));
    }

    #[test]
    fn test_resolve_single_path_arg_absolutizes_and_rejects_extra_args() {
        assert!(resolve_single_path_arg(&[], "usage: es efu <file.efu>").is_err());
        assert!(
            resolve_single_path_arg(&sv(&["a.efu", "extra.efu"]), "usage: es efu <file.efu>")
                .is_err()
        );

        let resolved =
            resolve_single_path_arg(&sv(&["relative_list.efu"]), "usage: es efu <file.efu>")
                .expect("resolve");
        assert!(
            Path::new(&resolved).is_absolute(),
            "expected absolute path, got {resolved}"
        );
        assert!(resolved.ends_with("relative_list.efu"));
    }
}
