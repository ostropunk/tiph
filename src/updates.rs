//! Finds out whether there is a newer version of the program at GitHub. For copies that no package manager keeps up to
//! date, such as an app for Mac. It only tells: nothing is downloaded or installed.
//!
//! GitHub is asked at most once a day, with `curl`, which every Mac has. Only ask if the user has agreed to it.
//! Nothing about the user, their files or their version is sent.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use semver::Version;

use crate::{app, settings};

const TIME_BETWEEN_QUESTIONS: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the versions of a program are published.
pub struct Releases {
    /// Its owner and name at GitHub, such as "ostropunk/digistiph". Each version there has a tag such as "v0.2.0".
    pub repository: &'static str,
    /// How the name of the file for this system ends, such as "-mac-arm64.zip". Versions without one don't count.
    pub file_ending: &'static str,
}

impl Releases {
    /// The newest version, if it is newer than `own_version`. Asks GitHub if that hasn't been done for a day, or if
    /// `asks_now`; otherwise, this is what GitHub said last time. It may take 20 seconds: call it on another thread
    /// than the window's.
    ///
    /// A test version, such as "0.2.0-test.1", or one marked as a pre-release at GitHub, is only for those whose own
    /// version has such a number.
    pub fn newer_version(&self, own_version: &str, asks_now: bool) -> Result<Option<Version>, String> {
        let now = crate::library::now();
        self.newer_version_at(now, &state_file(), own_version, asks_now, fetch)
    }

    /// The page at GitHub where the user can download this version.
    pub fn page(&self, version: &Version) -> String {
        format!("https://github.com/{}/releases/tag/v{version}", self.repository)
    }

    fn newer_version_at(
        &self,
        now: i64,
        state_file: &Path,
        own_version: &str,
        asks_now: bool,
        fetch: impl FnOnce(&str) -> Result<Vec<u8>, String>,
    ) -> Result<Option<Version>, String> {
        let own_version = Version::parse(own_version).map_err(|e| e.to_string())?;
        // (A file that can't be read is only a memory of what GitHub said: it is made anew.)
        let state = settings::read(state_file).unwrap_or_default();
        let last_asked = state.get("asked").and_then(toml::Value::as_integer);
        let takes_test_versions = !own_version.pre.is_empty();
        // (An answer for a test version may be another test version.)
        let is_same_kind =
            state.get("for-test-version").and_then(toml::Value::as_bool) == Some(takes_test_versions);
        // (If the clock has been turned back, the last time may be in the future.)
        let is_recent = last_asked
            .is_some_and(|asked| (0..TIME_BETWEEN_QUESTIONS.as_secs() as i64).contains(&(now - asked)));
        let newest = if is_recent && !asks_now {
            let newest = state.get("newest").filter(|_| is_same_kind);
            newest.and_then(|value| value.as_str()).and_then(|text| Version::parse(text).ok())
        } else {
            // The time is saved first, so that a question without an answer isn't repeated at once either.
            save_state(state_file, |state| drop(state.insert("asked".into(), now.into())))?;
            let address = format!("https://api.github.com/repos/{}/releases?per_page=30", self.repository);
            let newest = self.newest_in(&fetch(&address)?, takes_test_versions)?;
            save_state(state_file, |state| {
                state.insert("for-test-version".into(), takes_test_versions.into());
                match &newest {
                    Some(version) => state.insert("newest".into(), version.to_string().into()),
                    None => state.remove("newest"),
                };
            })?;
            newest
        };
        Ok(newest.filter(|version| *version > own_version))
    }

    /// The newest version in GitHub's answer that has a file for this system.
    fn newest_in(&self, answer: &[u8], takes_test_versions: bool) -> Result<Option<Version>, String> {
        let releases: serde_json::Value = serde_json::from_slice(answer).map_err(|e| e.to_string())?;
        let releases = releases.as_array().ok_or("GitHub's answer isn't a list of versions")?;
        let has_file = |release: &serde_json::Value| {
            let files = release["assets"].as_array().into_iter().flatten();
            files.filter_map(|file| file["name"].as_str()).any(|name| name.ends_with(self.file_ending))
        };
        let versions = releases.iter().filter(|release| release["draft"] != true && has_file(release));
        let versions = versions.filter_map(|release| {
            let version = Version::parse(release["tag_name"].as_str()?.strip_prefix('v')?).ok()?;
            let is_test_version = !version.pre.is_empty() || release["prerelease"] == true;
            (takes_test_versions || !is_test_version).then_some(version)
        });
        Ok(versions.max())
    }
}

/// Where the time of the last question and its answer are kept.
fn state_file() -> PathBuf {
    glib::user_cache_dir().join(app().command).join("updates.toml")
}

fn save_state(file: &Path, edit: impl FnOnce(&mut toml::Table)) -> Result<(), String> {
    if settings::read(file).is_err() {
        std::fs::remove_file(file).map_err(|e| e.to_string())?;
    }
    settings::change(file, edit)
}

/// Fetches what is at `address`. The error is what `curl` says went wrong.
fn fetch(address: &str) -> Result<Vec<u8>, String> {
    let output = Command::new("curl")
        // (`-q` leaves out the user's own settings for curl, and has to be first.)
        .args(["-q", "--silent", "--show-error", "--fail", "--location", "--proto", "=https"])
        .args(["--max-time", "20", "--max-redirs", "3", "--max-filesize", "5000000"])
        .args(["--header", "Accept: application/vnd.github+json", "--", address])
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const RELEASES: Releases = Releases { repository: "someone/program", file_ending: "-mac.zip" };
    const DAY: i64 = 24 * 60 * 60;

    /// GitHub's answer for versions with a tag, a file, and whether it is a draft.
    fn answer(versions: &[(&str, &str, bool)]) -> Vec<u8> {
        let releases: Vec<serde_json::Value> = versions
            .iter()
            .map(|(tag, file, is_draft)| {
                serde_json::json!({ "tag_name": tag, "draft": is_draft, "assets": [{ "name": file }] })
            })
            .collect();
        serde_json::to_vec(&releases).unwrap()
    }

    #[test]
    fn the_newest_version_with_a_file_is_found() {
        let versions = answer(&[
            ("v0.9.0", "program-mac.zip", false),
            ("v0.10.0", "program-mac.zip", false),
            ("v0.11.0", "program-linux.zip", false),
            ("v0.12.0", "program-mac.zip", true),
            ("v0.13.0-test.2", "program-mac.zip", false),
            ("v0.13.0-test.10", "program-mac.zip", false),
            ("nightly", "program-mac.zip", false),
            ("v../../other", "program-mac.zip", false),
        ]);
        let newest =
            |takes_test_versions| RELEASES.newest_in(&versions, takes_test_versions).unwrap().unwrap();
        assert_eq!(newest(false).to_string(), "0.10.0");
        assert_eq!(newest(true).to_string(), "0.13.0-test.10");
        assert_eq!(RELEASES.page(&newest(false)), "https://github.com/someone/program/releases/tag/v0.10.0");
        let marked =
            br#"[{ "tag_name": "v0.2.0", "prerelease": true, "assets": [{ "name": "a-mac.zip" }] }]"#;
        assert_eq!(RELEASES.newest_in(marked, false), Ok(None));
        assert_eq!(RELEASES.newest_in(marked, true).unwrap().unwrap().to_string(), "0.2.0");
        assert_eq!(RELEASES.newest_in(b"[]", true), Ok(None));
        assert!(RELEASES.newest_in(b"{\"message\": \"Not Found\"}", true).is_err());
        assert!(RELEASES.newest_in(b"<html>", true).is_err());
    }

    #[test]
    fn github_is_asked_once_a_day() {
        let temp_dir = TempDir::new("updates");
        let state_file = temp_dir.path().join("cache/updates.toml");
        let ask = |now, own_version, asks_now, newest_tag: &str| {
            let mut was_asked = false;
            let result = RELEASES.newer_version_at(now, &state_file, own_version, asks_now, |_| {
                was_asked = true;
                if newest_tag.is_empty() {
                    return Err("no network".into());
                }
                Ok(answer(&[(newest_tag, "program-mac.zip", false)]))
            });
            (was_asked, result.map(|version| version.map(|version| version.to_string())))
        };
        let found = |version: &str| Ok(Some(version.to_owned()));
        let start = 100 * DAY;
        assert_eq!(ask(start, "0.1.0", false, "v0.2.0"), (true, found("0.2.0")));
        // Until the next day, the answer is remembered. When the user has updated, it is no longer news.
        assert_eq!(ask(start + DAY - 1, "0.1.0", false, "v0.3.0"), (false, found("0.2.0")));
        assert_eq!(ask(start + 5, "0.2.0", false, "v0.3.0"), (false, Ok(None)));
        assert_eq!(ask(start + 5, "0.1.0", true, "v0.3.0"), (true, found("0.3.0")));
        // Without an answer, it isn't asked again until the day after, and what it said before still counts.
        assert_eq!(ask(start + 2 * DAY, "0.1.0", false, ""), (true, Err("no network".into())));
        assert_eq!(ask(start + 2 * DAY + 60, "0.1.0", false, "v0.4.0"), (false, found("0.3.0")));
        // An answer for a test version isn't for those who have left the test versions.
        assert_eq!(
            ask(start + 5 * DAY, "0.4.0-test.1", false, "v0.5.0-test.1"),
            (true, found("0.5.0-test.1"))
        );
        assert_eq!(ask(start + 5 * DAY + 1, "0.4.0", false, ""), (false, Ok(None)));
        // The clock was wrong and has been turned back.
        assert_eq!(ask(start, "0.1.0", false, "v0.4.0"), (true, found("0.4.0")));
        std::fs::write(&state_file, "asked = [").unwrap();
        assert_eq!(ask(start, "0.1.0", false, "v0.5.0"), (true, found("0.5.0")));
    }
}
