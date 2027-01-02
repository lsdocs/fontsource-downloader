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
    client::{PARTIAL_EXT, base_url, write_whole},
    error::{FontSourceError, Result},
};

/// The list of a package's versions.
const VERSIONS_URL: &str = "https://data.jsdelivr.com/v1/packages/npm/";
/// The files of a package. They never change for a version.
const PACKAGE_URL: &str = "https://cdn.jsdelivr.net/npm/";
/// How many files are downloaded at once.
const PARALLEL: usize = 8;

/// The npm scopes that have a font, the first before the second.
type Scopes = &'static [&'static str];
/// A variable font, or else the static one.
const ANY: Scopes = &["@fontsource-variable", STATIC_SCOPE];
/// The static font only.
const STATIC: Scopes = &[STATIC_SCOPE];
const STATIC_SCOPE: &str = "@fontsource";

/// Convert a `woff2` font file into the font that it holds.
///
/// The result is a `ttf` file, or an `otf` file (it starts with `OTTO`) for the few fonts
/// with PostScript outlines. None if `woff2` is no such file.
pub fn woff2_to_ttf(woff2: &[u8]) -> Option<Vec<u8>> {
    wuff::decompress_woff2(woff2).ok()
}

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
/// An ID gives itself. A few families have an ID that does not follow from their name
/// (`L'Internationale`): use the ID then, as in the address of the family's page on
/// Fontsource.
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
    /// The `family` is a name or an ID, see [`family_id`].
    ///
    /// Returns [`FontSourceError::VersionNotFound`] (with the newest version) if the family
    /// has no such version. `latest` or a part of a version is none.
    pub async fn whole_font(&self, family: &str, version: &str) -> Result<PathBuf> {
        self.whole(family, version, ANY, &self.cache_dir).await
    }

    /// Get a whole static font at a fixed `version` of its Fontsource package: the regular
    /// and the bold weight, upright and italic, as far as the family has them.
    ///
    /// A family without a regular weight gives the one that its package has as the default.
    ///
    /// This is for programs that cannot use a variable font, such as TeX. It differs from
    /// [`whole_font`][`FontSourceClient::whole_font()`] only for families that have a
    /// variable font. The font's directory is `<cache root>/static/<id>@<version>`, with the
    /// same files. They are `woff2` files too, see [`woff2_to_ttf`].
    pub async fn whole_static_font(&self, family: &str, version: &str) -> Result<PathBuf> {
        let cache = self.cache_dir.join("static");
        self.whole(family, version, STATIC, &cache).await
    }

    /// The font of the first of `scopes` that has one, in its directory in `cache`.
    async fn whole(
        &self,
        family: &str,
        version: &str,
        scopes: Scopes,
        cache: &Path,
    ) -> Result<PathBuf> {
        let id = checked_id(family)?;
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
        // Windows ignores a dot at the end of a name.
        let is_plain = version.starts_with(|c: char| c.is_ascii_digit())
            && !version.ends_with('.')
            && version.chars().all(plain);
        let name = format!("{id}@{version}");
        let font_dir = cache.join(&name);
        let stylesheet = font_dir.join(format!("{id}.css"));
        if is_plain && stylesheet.is_file() {
            return Ok(font_dir);
        }

        let (package, versions) = self.package(family, &id, scopes).await?;
        if !is_plain || !versions.versions.iter().any(|v| v.version == version) {
            return Err(FontSourceError::VersionNotFound {
                family: family.trim().to_string(),
                version: version.to_string(),
                newest: versions.tags.latest,
            });
        }

        create_dir(&font_dir.join("files"))?;
        let lock = wait_for_lock(cache.join(format!("{name}.lock"))).await?;
        // Another process may have been faster.
        if !stylesheet.is_file() {
            remove_partial_files(&font_dir);
            remove_partial_files(&font_dir.join("files"));
            self.download_package(&format!("{package}@{version}/"), &font_dir, &stylesheet)
                .await?;
        }
        drop(lock);
        Ok(font_dir)
    }

    /// The newest version of a family's Fontsource package, for
    /// [`whole_font`][`FontSourceClient::whole_font()`].
    pub async fn newest_version(&self, family: &str) -> Result<String> {
        let (_, versions) = self.package(family, &checked_id(family)?, ANY).await?;
        Ok(versions.tags.latest)
    }

    /// The newest version of a family's static package, for
    /// [`whole_static_font`][`FontSourceClient::whole_static_font()`].
    pub async fn newest_static_version(&self, family: &str) -> Result<String> {
        let id = checked_id(family)?;
        let (_, versions) = self.package(family, &id, STATIC).await?;
        Ok(versions.tags.latest)
    }

    /// The family's package and its versions, from the first of `scopes` that has one.
    async fn package(&self, family: &str, id: &str, scopes: Scopes) -> Result<(String, Versions)> {
        for scope in scopes {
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
        let downloaded = self
            .download_files(&mut tasks, &url, font_dir, wanted)
            .await;
        // No task writes any more when the lock is free.
        tasks.shutdown().await;
        downloaded?;
        write_whole(stylesheet, css.as_bytes())
    }

    async fn download_files(
        &self,
        tasks: &mut JoinSet<Result<()>>,
        url: &str,
        font_dir: &Path,
        files: Vec<String>,
    ) -> Result<()> {
        for file in files {
            let path = font_dir.join(&file);
            // From a download that was stopped.
            if path.is_file() {
                continue;
            }
            if tasks.len() >= PARALLEL {
                Self::next_task(tasks).await?;
            }
            let (client, url) = (self.clone(), format!("{url}{file}"));
            tasks.spawn(async move { write_whole(&path, &client.download(&url).await?) });
        }
        while !tasks.is_empty() {
            Self::next_task(tasks).await?;
        }
        Ok(())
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
        let usable = |sheet: &str, css: &[u8]| {
            woff2_only(&String::from_utf8_lossy(css)).ok_or_else(|| {
                FontSourceError::NoUsableFontFiles {
                    url: format!("{url}{sheet}"),
                }
            })
        };
        let (mut css, mut files) = usable("index.css", &index)?;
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
                let (more_css, more_files) = usable(&sheet, &more)?;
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

/// Remove what downloads left that were stopped. Only for the one that has the lock.
///
/// A file that is still being written is no loss: this download writes its own. What cannot
/// be removed is in nobody's way.
fn remove_partial_files(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == PARTIAL_EXT) {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|source| FontSourceError::CreateFontCacheDirFailed {
        path: path.display().to_string(),
        source,
    })
}

/// A stylesheet of a package with its `woff2` files only, and their paths.
///
/// Older packages name a `woff` file beside each. None if a font has no usable file: the
/// browser would use another font, and nobody would know.
fn woff2_only(css: &str) -> Option<(String, Vec<String>)> {
    let css = without_comments(css);
    let (mut result, mut files) = (String::new(), vec![]);
    let mut rest = css.as_str();
    while !rest.trim().is_empty() {
        // A declaration, or what stands before a block.
        let (part, after) = rest.split_at(end_of(rest, &['{', '}', ';']));
        let delimiter = after.chars().next()?;
        rest = &after[delimiter.len_utf8()..];
        let sources = part
            .trim_start()
            .strip_prefix("src")
            .and_then(|value| value.trim_start().strip_prefix(':'));
        if let Some(mut sources) = sources {
            let mut kept = vec![];
            while !sources.is_empty() {
                let (source, after) = sources.split_at(end_of(sources, &[',']));
                sources = after.strip_prefix(',').unwrap_or(after);
                if let Some((file, format)) = woff2_source(source) {
                    kept.push(format!("url(./{file}) {format}").trim_end().to_string());
                    files.push(file.to_string());
                }
            }
            if kept.is_empty() {
                return None;
            }
            result.push_str(&part[..part.len() - part.trim_start().len()]);
            result.push_str(&format!("src: {}", kept.join(", ")));
        } else {
            result.push_str(part);
        }
        result.push(delimiter);
    }
    (!files.is_empty()).then(|| (result + "\n", files))
}

/// The path and the format of `url(./files/<name>.woff2) format(...)`.
fn woff2_source(source: &str) -> Option<(&str, &str)> {
    let (url, format) = source.trim().strip_prefix("url(")?.split_once(')')?;
    let url = url.trim().trim_matches(['"', '\'']);
    let file = url.strip_prefix("./").unwrap_or(url);
    is_woff2_path(file).then_some((file, format.trim()))
}

/// Where the first of some characters is, outside of quotes and parentheses, or the end.
fn end_of(css: &str, ends: &[char]) -> usize {
    let (mut quote, mut depth) = (None, 0_usize);
    for (at, c) in css.char_indices() {
        match (quote, c) {
            (Some(open), _) => {
                if c == open {
                    quote = None;
                }
            }
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            _ if depth == 0 && ends.contains(&c) => return at,
            _ => {}
        }
    }
    css.len()
}

fn without_comments(css: &str) -> String {
    let mut result = String::new();
    let mut rest = css;
    while let Some((before, comment)) = rest.split_once("/*") {
        result.push_str(before);
        rest = comment.split_once("*/").map_or("", |(_, after)| after);
    }
    result + rest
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

    const ROMAN: &str = "@font-face {\n  font-family: 'Inter Variable';\n  font-style: normal;\n  src: url(./files/inter-latin-wght-normal.woff2) format('woff2-variations');\n}\n";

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

    /// The static package of a family that has a variable one too.
    fn static_inter() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "@fontsource/inter",
                r#"{"tags":{"latest":"6.0.4"},"versions":[{"version":"6.0.4"},{"version":"6.0.3"}]}"#,
            ),
            (
                "@fontsource/inter@6.0.3/index.css",
                "@font-face { font-weight: 400; src: url(./files/inter-latin-400-normal.woff2); }",
            ),
            (
                "@fontsource/inter@6.0.3/400-italic.css",
                "@font-face { font-weight: 400; src: url(./files/inter-latin-400-italic.woff2); }",
            ),
            (
                "@fontsource/inter@6.0.3/700.css",
                "@font-face { font-weight: 700; src: url(./files/inter-latin-700-normal.woff2); }",
            ),
            (
                "@fontsource/inter@6.0.3/700-italic.css",
                "@font-face { font-weight: 700; src: url(./files/inter-latin-700-italic.woff2); }",
            ),
            ("@fontsource/inter@6.0.3/LICENSE", "OFL"),
            (
                "@fontsource/inter@6.0.3/files/inter-latin-400-normal.woff2",
                "400",
            ),
            (
                "@fontsource/inter@6.0.3/files/inter-latin-400-italic.woff2",
                "400i",
            ),
            (
                "@fontsource/inter@6.0.3/files/inter-latin-700-normal.woff2",
                "700",
            ),
            (
                "@fontsource/inter@6.0.3/files/inter-latin-700-italic.woff2",
                "700i",
            ),
        ]
    }

    /// Both forms of one version have a directory of their own.
    #[tokio::test]
    async fn static_font_of_a_variable_family() {
        let (_server, tmp) = setup(&[inter(), static_inter()].concat()).await;
        let client = client(&tmp);

        let variable = client.whole_font("Inter", "6.0.3").await.unwrap();
        let fixed = client.whole_static_font("Inter", "6.0.3").await.unwrap();

        assert_eq!(fixed, tmp.path().join("static").join("inter@6.0.3"));
        assert_eq!(names(&fixed), ["LICENSE", "files", "inter.css"]);
        assert_eq!(
            names(&fixed.join("files")),
            [
                "inter-latin-400-italic.woff2",
                "inter-latin-400-normal.woff2",
                "inter-latin-700-italic.woff2",
                "inter-latin-700-normal.woff2"
            ]
        );
        assert_eq!(read(&fixed, "files/inter-latin-700-italic.woff2"), "700i");
        assert_eq!(read(&fixed, "inter.css").matches("@font-face").count(), 4);
        assert_eq!(names(&variable.join("files")).len(), 2);
        assert!(read(&variable, "inter.css").contains("wght-normal"));
        assert_eq!(client.newest_version("Inter").await.unwrap(), "6.0.3");
        assert_eq!(
            client.newest_static_version("Inter").await.unwrap(),
            "6.0.4"
        );
    }

    #[tokio::test]
    async fn static_font_makes_no_request_when_cached() {
        let (server, tmp) = setup(&static_inter()).await;
        let first = client(&tmp)
            .whole_static_font("Inter", "6.0.3")
            .await
            .unwrap();
        drop(server);
        unsafe {
            std::env::set_var("FONTSOURCE_API", "http://127.0.0.1:1/");
        }

        let second = client(&tmp)
            .whole_static_font("inter", "6.0.3")
            .await
            .unwrap();

        assert_eq!(first, second);
    }

    /// The variable font never stands in for a static one.
    #[tokio::test]
    async fn unknown_static_fonts() {
        let (_server, tmp) = setup(&[inter(), static_inter()].concat()).await;
        for version in ["6.0.2", "latest", "../../x"] {
            let err = client(&tmp)
                .whole_static_font("Inter", version)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, FontSourceError::VersionNotFound { newest, .. } if newest == "6.0.4"),
                "expected VersionNotFound, got {err:?}"
            );
        }

        let (_server, tmp) = setup(&inter()).await;
        for err in [
            client(&tmp)
                .whole_static_font("Inter", "6.0.3")
                .await
                .unwrap_err(),
            client(&tmp)
                .newest_static_version("Inter")
                .await
                .unwrap_err(),
        ] {
            assert!(
                matches!(err, FontSourceError::FontFamilyNotFound { .. }),
                "expected FontFamilyNotFound, got {err:?}"
            );
        }
        assert_eq!(names(tmp.path()), [""; 0]);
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
        // What a killed process leaves.
        for left in ["inter.1-0.part", "files/inter-latin-wght-italic.1-1.part"] {
            fs::write(tmp.path().join("inter@6.0.3").join(left), "HALF").unwrap();
        }

        server
            .mock(
                "GET",
                "/npm/@fontsource-variable/inter@6.0.3/files/inter-latin-wght-italic.woff2",
            )
            .with_body("ITALIC")
            .create_async()
            .await;
        let dir = client.whole_font("Inter", "6.0.3").await.unwrap();
        assert_eq!(names(&dir), ["LICENSE", "files", "inter.css"]);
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
    fn ttf_from_woff2() {
        let ttf = woff2_to_ttf(include_bytes!("../tests/assets/test-family.woff2")).unwrap();
        assert!(ttf.starts_with(&[0, 1, 0, 0]));
        for other in [&b""[..], b"wOF2", b"wOF2 and no more", &ttf] {
            assert_eq!(woff2_to_ttf(other), None);
        }
    }

    #[test]
    fn family_ids() {
        for family in ["Roboto Mono", " roboto-mono ", "ROBOTO  mono"] {
            assert_eq!(family_id(family), "roboto-mono");
        }
    }

    /// The forms that stylesheets of packages have, and those that they could have.
    #[test]
    fn stylesheet_forms() {
        let one = "@font-face { src: url(./files/a.woff2) format('woff2'); font-weight: 400 }";
        for css in [
            "@font-face { src: url('./files/a.woff2') format('woff2'), url('./files/a.woff') format('woff'); font-weight: 400 }",
            "@font-face { src: local('A, b;'), url( \"files/a.woff2\" ) format('woff2'); font-weight: 400 }",
            "@font-face { src:\n    url('./files/a.woff2') format('woff2'), /* Chrome, 36+; */\n    url('./files/a.woff') format('woff'); font-weight: 400 }",
            "/* src: old */@font-face { src: url(./files/a.woff2) format('woff2'); font-weight: 400 }",
        ] {
            let (result, files) = woff2_only(css).unwrap();
            assert_eq!(result.trim(), one, "from {css}");
            assert_eq!(files, ["files/a.woff2"], "from {css}");
        }
        let minified = "@font-face{font-family:A;src:url(./files/a.woff2)format('woff2');unicode-range:U+0-FF}@font-face{font-weight:700;src:url(./files/b.woff2)}";
        let (result, files) = woff2_only(minified).unwrap();
        assert_eq!(files, ["files/a.woff2", "files/b.woff2"]);
        assert!(
            result.contains(";unicode-range:U+0-FF}@font-face{font-weight:700;"),
            "{result}"
        );
        assert!(
            result.trim_end().ends_with("url(./files/b.woff2)}"),
            "{result}"
        );
    }

    /// A rule without a file is an error: the browser would use another font.
    #[test]
    fn stylesheets_without_files() {
        for css in [
            "",
            "body { color: red }",
            "@font-face { src: url(./files/a.woff); }",
            "@font-face { src: url(./files/a.woff2); } @font-face { src: local('A'); }",
            "@font-face { src: url(./files/a-[0].woff2); }",
            "@font-face { src: url(./files/a.woff2",
            // Never a file outside of the font's directory.
            "@font-face { src: url(./files/../../x.woff2); }",
            "@font-face { src: url(./files/..\\x.woff2); }",
            "@font-face { src: url(./x.woff2); }",
            "@font-face { src: url(https://example.com/x.woff2); }",
        ] {
            assert_eq!(woff2_only(css), None, "from {css}");
        }
    }

    /// Nothing is cached for a package whose stylesheet has no usable file.
    #[tokio::test]
    async fn package_without_usable_files() {
        let (_server, tmp) = setup(&[
            (
                "@fontsource/old",
                r#"{"tags":{"latest":"5.0.0"},"versions":[{"version":"5.0.0"}]}"#,
            ),
            (
                "@fontsource/old@5.0.0/index.css",
                "@font-face { src: url(./files/a-[0].woff2); }",
            ),
            ("@fontsource/old@5.0.0/LICENSE", "OFL"),
        ])
        .await;
        for _ in 0..2 {
            let err = client(&tmp).whole_font("Old", "5.0.0").await.unwrap_err();
            assert!(
                matches!(&err, FontSourceError::NoUsableFontFiles { url } if url.ends_with("/index.css")),
                "expected NoUsableFontFiles, got {err:?}"
            );
        }
        assert!(!tmp.path().join("old@5.0.0/old.css").exists());
    }

    /// Windows finds `x@6.0.3` under the name `x@6.0.3.` too.
    #[tokio::test]
    async fn cached_version_with_a_dot_at_its_end() {
        let (_server, tmp) = setup(&inter()).await;
        client(&tmp).whole_font("Inter", "6.0.3").await.unwrap();

        let err = client(&tmp)
            .whole_font("Inter", "6.0.3.")
            .await
            .unwrap_err();

        assert!(
            matches!(err, FontSourceError::VersionNotFound { .. }),
            "{err:?}"
        );
    }
}
