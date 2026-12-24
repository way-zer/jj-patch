pub(crate) fn first_line(desc: &str) -> &str {
    desc.lines().next().unwrap_or("")
}

pub(crate) fn commit_description(line: &str, body: Option<&str>) -> String {
    match body {
        Some(body) if !body.is_empty() => format!("{line}\n\n{body}"),
        _ => line.to_string(),
    }
}

/// Trailer key attached to every jjpatch intermediate commit, binding it to
/// the workspace that created it.
pub(crate) const WORKSPACE_MARKER_KEY: &str = "Jjpatch-Workspace";

pub(crate) fn with_marker(description: &str, workspace: &str) -> String {
    let description = description.trim_end_matches('\n');
    let marker = format!("{WORKSPACE_MARKER_KEY}: {workspace}");
    if description.is_empty() {
        marker
    } else {
        format!("{description}\n\n{marker}")
    }
}

pub(crate) fn marker_workspace(desc: &str) -> Option<String> {
    jj_lib::trailer::parse_description_trailers(desc)
        .into_iter()
        .find(|trailer| trailer.key == WORKSPACE_MARKER_KEY)
        .map(|trailer| trailer.value)
}

/// Removes the trailing jjpatch workspace marker paragraph from a description.
pub(crate) fn strip_marker(desc: &str) -> String {
    let trimmed = desc.trim_end_matches('\n');
    if marker_workspace(desc).is_none() {
        return trimmed.to_string();
    }
    if let Some((head, tail)) = trimmed.rsplit_once("\n\n") {
        if !tail.is_empty()
            && tail
                .lines()
                .all(|line| line.trim_start().starts_with("Jjpatch-"))
        {
            return head.trim_end_matches('\n').to_string();
        }
    }
    trimmed.to_string()
}

pub(crate) fn is_legacy_marker(desc: &str) -> bool {
    let t = first_line(desc).trim();
    t.starts_with("[VENDOR] ") || t.starts_with("[EXEC] ") || t.starts_with("[PATCH] ")
}

/// Extracts the body of a commit description, dropping the first line and at
/// most one leading blank separator line (the format produced by apply).
pub(crate) fn description_body(desc: &str) -> String {
    let desc = strip_marker(desc);
    let rest = desc.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    rest.trim_end_matches('\n').to_string()
}

pub(crate) fn is_marker(desc: &str) -> bool {
    marker_workspace(desc).is_some() || is_legacy_marker(desc)
}

pub(crate) fn with_failed_trailer(description: &str, detail: &str) -> String {
    let detail = detail.replace('\n', " ");
    format!(
        "{}\nJjpatch-Failed: {}\n",
        description.trim_end_matches('\n'),
        detail
    )
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_marker_round_trip() {
        let description = with_marker(
            &commit_description("[PATCH] 0001-change.patch", Some("preamble line")),
            "default",
        );
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(description_body(&description), "preamble line");
        assert_eq!(
            strip_marker(&description),
            "[PATCH] 0001-change.patch\n\npreamble line"
        );
        assert_eq!(
            first_line(&strip_marker(&description)),
            "[PATCH] 0001-change.patch"
        );
        assert!(is_marker(&description));
    }

    #[test]
    fn marker_survives_description_edit() {
        let description = with_marker("edited description", "default");
        assert!(is_marker(&description));
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(strip_marker(&description), "edited description");
    }

    #[test]
    fn legacy_marker_has_no_workspace_binding() {
        let description = commit_description("[EXEC] true", None);
        assert!(is_marker(&description));
        assert_eq!(marker_workspace(&description), None);
        assert_eq!(strip_marker(&description), "[EXEC] true");
    }

    #[test]
    fn failed_trailer_is_stripped_with_workspace_marker() {
        let description = with_failed_trailer(
            &with_marker(&commit_description("[EXEC] false", None), "default"),
            "exec exit status: 1",
        );
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(strip_marker(&description), "[EXEC] false");
        assert_eq!(first_line(&strip_marker(&description)), "[EXEC] false");
    }
}
