//! Whole fonts at a fixed version, from Fontsource's npm packages.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use tokio::task::JoinSet;

use crate::{
    FontSourceClient,
    caching::wait_for_lock,
    client::{base_url, write_whole},
    error::{FontSourceError, Result},
};

/// The list of a package's versions.
const VERSIONS_URL: &str = "https://data.jsdelivr.com/v1/packages/npm/";
/// The files of a package. They never change for a version.
const PACKAGE_URL: &str = "https://cdn.jsdelivr.net/npm/";
/// How many files are downloaded at once.
const PARALLEL: usize = 8;

#[derive(Deserialize)]
struct Versions {
    tags: Tags,
    versions: Vec<Version>,
}

#[derive(Deserialize)]
struct Tags {
    latest: String,
}

#[derive(Deserialize)]
struct Version {
    version: String,
}

/// The ID of a font family: `roboto-mono` for `Roboto Mono`.
///
/// An ID gives itself.
pub fn family_id(family: &str) -> String {
    family
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

impl FontSourceClient {
    /// Get a whole font family at a fixed `version` of its Fontsource package.
    ///
    /// Returns the font's directory in the cache, `<cache root>/<id>@<version>`. It has
    ///
    /// - `<id>.css`, a stylesheet with the `@font-face` rules of every subset, upright and
    ///   italic. Its URLs are relative (`./files/...`).
    /// - `files/`, the `woff2` files that the stylesheet names.
    /// - `LICENSE`, the font's license.
    ///
    /// This is the variable font, if the family has one. Otherwise it is the static font in
    /// its regular and bold weights.
    ///
    /// Files of a version never change. So a cached font needs no network at all, and its
    /// stylesheet appears in the cache when the font is complete.
    ///
    /// Returns [`FontSourceError::VersionNotFound`] (with the newest version) if the family
    /// has no such version. `latest` or a part of a version is none.
    pub async fn whole_font(&self, family: &str, version: &str) -> Result<PathBuf> {
        let id = checked_id(family)?;
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
        let is_plain =
            version.starts_with(|c: char| c.is_ascii_digit()) && version.chars().all(plain);
        let name = format!("{id}@{version}");
        let font_dir = self.cache_dir.join(&name);
        let stylesheet = font_dir.join(format!("{id}.css"));
        if is_plain && stylesheet.is_file() {
            return Ok(font_dir);
        }

        let (package, versions) = self.package(family, &id).await?;
        if !is_plain || !versions.versions.iter().any(|v| v.version == version) {
            return Err(FontSourceError::VersionNotFound {
                family: family.trim().to_string(),
                version: version.to_string(),
                newest: versions.tags.latest,
            });
        }

        create_dir(&font_dir.join("files"))?;
        let lock = wait_for_lock(self.cache_dir.join(format!("{name}.lock"))).await?;
        // Another process may have been faster.
        if !stylesheet.is_file() {
            self.download_package(&format!("{package}@{version}/"), &font_dir, &stylesheet)
                .await?;
        }
        drop(lock);
        Ok(font_dir)
    }

    /// The newest version of a family's Fontsource package, for
    /// [`whole_font`][`FontSourceClient::whole_font()`].
    pub async fn newest_version(&self, family: &str) -> Result<String> {
        let (_, versions) = self.package(family, &checked_id(family)?).await?;
        Ok(versions.tags.latest)
    }

    /// The family's package and its versions: the variable font's, if there is one.
    async fn package(&self, family: &str, id: &str) -> Result<(String, Versions)> {
        for scope in ["@fontsource-variable", "@fontsource"] {
            let package = format!("{scope}/{id}");
            let url = base_url(VERSIONS_URL) + &package;
            if let Some(json) = self.download_optional(&url).await? {
                let versions = serde_json::from_slice(&json).map_err(|source| {
                    FontSourceError::ParseResponseFailed {
                        task: "getting the versions of a font",
                        source,
                    }
                })?;
                return Ok((package, versions));
            }
        }
        Err(FontSourceError::FontFamilyNotFound {
            family: family.trim().to_string(),
        })
    }

    /// Download what the font needs of a package. The stylesheet is last.
    async fn download_package(
        &self,
        package: &str,
        font_dir: &Path,
        stylesheet: &Path,
    ) -> Result<()> {
        let url = base_url(PACKAGE_URL) + package;
        let (css, files) = self.stylesheet(&url).await?;

        let mut wanted = vec!["LICENSE".to_string()];
        wanted.extend(files);
        let mut tasks = JoinSet::new();
        for file in wanted {
            let path = font_dir.join(&file);
            // From a download that was stopped.
            if path.is_file() {
                continue;
            }
            if tasks.len() >= PARALLEL {
                Self::next_task(&mut tasks).await?;
            }
            let (client, url) = (self.clone(), format!("{url}{file}"));
            tasks.spawn(async move { write_whole(&path, &client.download(&url).await?) });
        }
        while !tasks.is_empty() {
            Self::next_task(&mut tasks).await?;
        }
        write_whole(stylesheet, css.as_bytes())
    }

    async fn next_task(tasks: &mut JoinSet<Result<()>>) -> Result<()> {
        match tasks.join_next().await {
            Some(joined) => joined.map_err(|source| FontSourceError::ConcurrentTaskFailed {
                task: "downloading the files of a font",
                source,
            })?,
            None => Ok(()),
        }
    }

    /// The font's rules, from several stylesheets of its package, and the files they name.
    async fn stylesheet(&self, url: &str) -> Result<(String, Vec<String>)> {
        let index = self.download(&format!("{url}index.css")).await?;
        let (mut css, mut files) = woff2_only(&String::from_utf8_lossy(&index));
        // `index.css` is upright, and of one axis or weight, which its files name:
        // `inter-latin-wght-normal.woff2`, `lato-latin-400-normal.woff2`.
        let kind = files
            .first()
            .and_then(|file| file.split_once("-normal"))
            .and_then(|(before, _)| before.rsplit_once('-'))
            .map(|(_, kind)| kind.to_string());
        let mut sheets = vec![];
        if let Some(kind) = kind {
            sheets.push(format!("{kind}-italic.css"));
            if kind.parse::<u16>().is_ok() && kind != "700" {
                sheets.extend(["700.css".to_string(), "700-italic.css".to_string()]);
            }
        }
        for sheet in sheets {
            if let Some(more) = self.download_optional(&format!("{url}{sheet}")).await? {
                let (more_css, more_files) = woff2_only(&String::from_utf8_lossy(&more));
                css.push('\n');
                css.push_str(&more_css);
                files.extend(more_files);
            }
        }
        files.sort();
        files.dedup();
        Ok((css, files))
    }

    /// The content of a file on the CDN, or none if there is no such file.
    async fn download_optional(&self, url: &str) -> Result<Option<Vec<u8>>> {
        match self.download(url).await {
            Err(FontSourceError::FontDownloadFailed { source, .. })
                if source.status() == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                Ok(None)
            }
            other => other.map(Some),
        }
    }
}

/// The ID of a family. It becomes a part of paths and URLs, so what cannot be one is no family.
fn checked_id(family: &str) -> Result<String> {
    let id = family_id(family);
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if id.is_empty() || !id.chars().all(plain) {
        return Err(FontSourceError::FontFamilyNotFound {
            family: family.trim().to_string(),
        });
    }
    Ok(id)
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|source| FontSourceError::CreateFontCacheDirFailed {
        path: path.display().to_string(),
        source,
    })
}

/// A stylesheet of a package with its `woff2` files only, and their paths.
///
/// Older packages name a `woff` file beside each.
fn woff2_only(css: &str) -> (String, Vec<String>) {
    const URL: &str = "url(./";
    let (mut result, mut files) = (String::new(), vec![]);
    for line in css.replace("\r\n", "\n").lines() {
        let Some((before, sources)) = line.split_once("src:") else {
            result.push_str(line);
            result.push('\n');
            continue;
        };
        let mut kept = vec![];
        for source in sources.trim_end_matches(';').split(',').map(str::trim) {
            let file = source
                .strip_prefix(URL)
                .and_then(|rest| rest.split_once(')'))
                .map(|(file, _)| file)
                .filter(|file| is_woff2_path(file));
            if let Some(file) = file {
                files.push(file.to_string());
                kept.push(source);
            }
        }
        result.push_str(&format!("{before}src: {};\n", kept.join(", ")));
    }
    (result, files)
}

/// Whether this is `files/<name>.woff2`, and so stays in the font's directory.
fn is_woff2_path(file: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    file.strip_prefix("files/")
        .is_some_and(|name| name.ends_with(".woff2") && name.chars().all(plain))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    const ROMAN: &str = "/* inter-latin-wght-normal */\n@font-face {\n  font-family: 'Inter Variable';\n  font-style: normal;\n  src: url(./files/inter-latin-wght-normal.woff2) format('woff2-variations');\n}\n";

    /// A server with the files of some packages, and a client for it.
    async fn setup(files: &[(&str, &str)]) -> (mockito::ServerGuard, tempfile::TempDir) {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", mockito::Matcher::Any)
            .with_status(404)
            // mockito prefers a mock that still expects a request.
            .expect(0)
            .create_async()
            .await;
        for (path, body) in files {
            let path = if path.contains("@6") || path.contains("@5") {
                format!("/npm/{path}")
            } else {
                format!("/v1/packages/npm/{path}")
            };
            server
                .mock("GET", path.as_str())
                .with_body(body)
                .create_async()
                .await;
        }
        unsafe {
            std::env::set_var("FONTSOURCE_API", server.url() + "/");
        }
        (server, tempfile::tempdir().unwrap())
    }

    fn client(tmp: &tempfile::TempDir) -> FontSourceClient {
        FontSourceClient::with_cache_root(tmp.path()).unwrap()
    }

    const VERSIONS: &str =
        r#"{"tags":{"latest":"6.0.3"},"versions":[{"version":"6.0.3"},{"version":"6.0.2"}]}"#;

    fn inter() -> Vec<(&'static str, &'static str)> {
        vec![
            ("@fontsource-variable/inter", VERSIONS),
            ("@fontsource-variable/inter@6.0.3/index.css", ROMAN),
            (
                "@fontsource-variable/inter@6.0.3/wght-italic.css",
                "@font-face {\n  src: url(./files/inter-latin-wght-italic.woff2) format('woff2-variations');\n}\n",
            ),
            ("@fontsource-variable/inter@6.0.3/LICENSE", "OFL"),
            (
                "@fontsource-variable/inter@6.0.3/files/inter-latin-wght-normal.woff2",
                "NORMAL",
            ),
            (
                "@fontsource-variable/inter@6.0.3/files/inter-latin-wght-italic.woff2",
                "ITALIC",
            ),
        ]
    }

    fn read(dir: &Path, file: &str) -> String {
        fs::read_to_string(dir.join(file)).unwrap()
    }

    /// What is in a directory, in order.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn whole_variable_font() {
        let (_server, tmp) = setup(&inter()).await;

        let dir = client(&tmp).whole_font("Inter", "6.0.3").await.unwrap();

        assert_eq!(dir, tmp.path().join("inter@6.0.3"));
        assert_eq!(names(&dir), ["LICENSE", "files", "inter.css"]);
        assert_eq!(read(&dir, "LICENSE"), "OFL");
        let css = read(&dir, "inter.css");
        assert!(css.starts_with(ROMAN), "{css}");
        assert!(css.contains("url(./files/inter-latin-wght-italic.woff2)"));
        assert_eq!(
            names(&dir.join("files")),
            [
                "inter-latin-wght-italic.woff2",
                "inter-latin-wght-normal.woff2"
            ]
        );
        assert_eq!(read(&dir, "files/inter-latin-wght-normal.woff2"), "NORMAL");
    }

    #[tokio::test]
    async fn whole_font_makes_no_request_when_cached() {
        let (server, tmp) = setup(&inter()).await;
        let first = client(&tmp).whole_font("Inter", "6.0.3").await.unwrap();
        drop(server);
        unsafe {
            std::env::set_var("FONTSOURCE_API", "http://127.0.0.1:1/");
        }

        let second = client(&tmp).whole_font("inter", "6.0.3").await.unwrap();

        assert_eq!(first, second);
    }

    /// An older package: `woff` beside `woff2`, and no italic.
    #[tokio::test]
    async fn static_family() {
        let (_server, tmp) = setup(&[
            (
                "@fontsource/lato",
                r#"{"tags":{"latest":"5.2.5"},"versions":[{"version":"5.2.5"}]}"#,
            ),
            (
                "@fontsource/lato@5.2.5/index.css",
                "@font-face {\n  src: url(./files/lato-latin-400-normal.woff2) format('woff2'), url(./files/lato-latin-400-normal.woff) format('woff');\n}\n",
            ),
            (
                "@fontsource/lato@5.2.5/700.css",
                "@font-face {\n  src: url(./files/lato-latin-700-normal.woff2) format('woff2'), url(./files/lato-latin-700-normal.woff) format('woff');\n}\n",
            ),
            ("@fontsource/lato@5.2.5/LICENSE", "OFL"),
            ("@fontsource/lato@5.2.5/files/lato-latin-400-normal.woff2", "400"),
            ("@fontsource/lato@5.2.5/files/lato-latin-700-normal.woff2", "700"),
        ])
        .await;
        let client = client(&tmp);

        let dir = client.whole_font("Lato", "5.2.5").await.unwrap();

        assert_eq!(
            read(&dir, "lato.css"),
            "@font-face {\n  src: url(./files/lato-latin-400-normal.woff2) format('woff2');\n}\n\n@font-face {\n  src: url(./files/lato-latin-700-normal.woff2) format('woff2');\n}\n"
        );
        assert_eq!(names(&dir.join("files")).len(), 2);
        assert_eq!(client.newest_version("Lato").await.unwrap(), "5.2.5");
    }

    /// The static font never stands in for a version that the variable one has not.
    #[tokio::test]
    async fn unknown_versions() {
        let mut files = inter();
        files.push((
            "@fontsource/inter",
            r#"{"tags":{"latest":"6.0.9"},"versions":[{"version":"6.0.9"}]}"#,
        ));
        let (_server, tmp) = setup(&files).await;
        let client = client(&tmp);

        for version in ["6.0.9", "latest", "6", "", "../../x", "6.0.3/.."] {
            let err = client.whole_font(" Inter ", version).await.unwrap_err();
            let FontSourceError::VersionNotFound {
                family,
                version: of,
                newest,
            } = err
            else {
                panic!("expected VersionNotFound, got {err:?}");
            };
            assert_eq!(
                (family.as_str(), of.as_str(), newest.as_str()),
                ("Inter", version, "6.0.3")
            );
        }
        assert_eq!(names(tmp.path()), [""; 0]);
    }

    #[tokio::test]
    async fn unknown_families() {
        let (_server, tmp) = setup(&[]).await;
        for family in ["Nope", "", "../x", "a/b", "x@1", "caf\u{e9}"] {
            for err in [
                client(&tmp).whole_font(family, "6.0.3").await.unwrap_err(),
                client(&tmp).newest_version(family).await.unwrap_err(),
            ] {
                assert!(
                    matches!(err, FontSourceError::FontFamilyNotFound { .. }),
                    "expected FontFamilyNotFound, got {err:?}"
                );
            }
        }
    }

    /// Half a font is not taken for a whole one, and the next call completes it.
    #[tokio::test]
    async fn stopped_download_is_completed() {
        let mut files = inter();
        files.pop();
        let (mut server, tmp) = setup(&files).await;
        let client = client(&tmp);

        for _ in 0..2 {
            let err = client.whole_font("Inter", "6.0.3").await.unwrap_err();
            assert!(
                matches!(err, FontSourceError::FontDownloadFailed { .. }),
                "expected FontDownloadFailed, got {err:?}"
            );
        }
        assert!(!tmp.path().join("inter@6.0.3/inter.css").exists());

        server
            .mock(
                "GET",
                "/npm/@fontsource-variable/inter@6.0.3/files/inter-latin-wght-italic.woff2",
            )
            .with_body("ITALIC")
            .create_async()
            .await;
        let dir = client.whole_font("Inter", "6.0.3").await.unwrap();
        assert_eq!(read(&dir, "files/inter-latin-wght-italic.woff2"), "ITALIC");
        assert_eq!(names(&dir.join("files")).len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_at_once() {
        let (_server, tmp) = setup(&inter()).await;
        let mut tasks = JoinSet::new();
        for _ in 0..4 {
            let client = client(&tmp);
            tasks.spawn(async move { client.whole_font("Inter", "6.0.3").await.unwrap() });
        }
        while let Some(dir) = tasks.join_next().await {
            let dir = dir.unwrap();
            assert_eq!(names(&dir), ["LICENSE", "files", "inter.css"]);
            assert_eq!(names(&dir.join("files")).len(), 2);
        }
    }

    #[test]
    fn family_ids() {
        for family in ["Roboto Mono", " roboto-mono ", "ROBOTO  mono"] {
            assert_eq!(family_id(family), "roboto-mono");
        }
    }

    /// A file outside of the font's directory is never written.
    #[test]
    fn only_files_of_the_package() {
        for url in [
            "./files/../../x.woff2",
            "./files/..\\x.woff2",
            "./x.woff2",
            "https://example.com/x.woff2",
        ] {
            let (_, files) = woff2_only(&format!("  src: url({url}) format('woff2');"));
            assert!(files.is_empty(), "{url} gave {files:?}");
        }
    }
}
