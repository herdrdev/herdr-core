//! Before a discard drops changes, they are committed (detached, parent HEAD)
//! with a scratch index, so the person's index is untouched, and kept under
//! `refs/herdr/discarded/<utc time>-<random>`. `git restore --source=<ref> -- <path>`
//! brings a file back.

use super::*;

const WHO: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "herdr-core"),
    ("GIT_AUTHOR_EMAIL", "herdr-core@localhost"),
    ("GIT_COMMITTER_NAME", "herdr-core"),
    ("GIT_COMMITTER_EMAIL", "herdr-core@localhost"),
];

/// Saves the work tree's `paths` and returns the ref that keeps them.
pub(super) async fn save(core: Ctx<'_>, repo: &Repo, paths: &[&str]) -> Result<String, RpcError> {
    let index = core.paths.state.join(format!("discard-{}.index", crate::platform::random_hex()));
    let saved = commit(core, repo, paths, &index.display().to_string()).await;
    let _ = std::fs::remove_file(&index);
    let sha = saved?;
    let at = utc_stamp(crate::runtime::now_ms());
    let name = format!("refs/herdr/discarded/{at}-{}", &crate::platform::random_hex()[..8]);
    git(core, &repo.root, &["update-ref", &name, &sha], None, READ_S).await?;
    Ok(name)
}

async fn commit(core: Ctx<'_>, repo: &Repo, paths: &[&str], index: &str) -> Result<String, RpcError> {
    let with_index = |extra: &[(&'static str, &'static str)]| -> Vec<(String, String)> {
        std::iter::once(("GIT_INDEX_FILE".to_string(), index.to_string()))
            .chain(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())))
            .collect()
    };
    let head = git(core, &repo.root, &["rev-parse", "--verify", "-q", "HEAD"], None, READ_S).await.ok();
    let head = head.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|h| !h.is_empty());
    let start: Vec<&str> = match &head {
        Some(h) => vec!["read-tree", h],
        None => vec!["read-tree", "--empty"],
    };
    git_in(core, &repo.root, &start, &with_index(&[]), None).await?;
    let add: Vec<&str> = ["add", "-A", "--"].into_iter().chain(paths.iter().copied()).collect();
    git_in(core, &repo.root, &add, &with_index(&[]), None).await?;
    let tree = git_in(core, &repo.root, &["write-tree"], &with_index(&[]), None).await?;
    let tree = String::from_utf8_lossy(&tree.stdout).trim().to_string();
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(h) = &head {
        args.extend(["-p", h.as_str()]);
    }
    args.extend(["-m", "discarded by herdr-core"]);
    let made = git_in(core, &repo.root, &args, &with_index(WHO), None).await?;
    Ok(String::from_utf8_lossy(&made.stdout).trim().to_string())
}

/// `20261130T203000Z` from milliseconds since the epoch (UTC, no dependency).
fn utc_stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{h:02}{m:02}{s:02}Z")
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_names_sort_by_time() {
        assert_eq!(super::utc_stamp(0), "19700101T000000Z");
        assert_eq!(super::utc_stamp(1_796_066_032_157), "20261130T191352Z");
        assert_eq!(super::utc_stamp(951_782_400_000), "20000229T000000Z");
    }
}
