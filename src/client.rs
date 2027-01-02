#[cfg(feature = "pyo3")]
use pyo3::prelude::*;

use reqwest::{Client, ClientBuilder};
use serde::de::DeserializeOwned;
use tokio::task::JoinSet;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use crate::{
    caching::{
        AXIS_REGISTRY_CACHE_FILE, AxisRegistryCacheInfo, CACHE_LOCK_EXT, DEFAULT_METADATA_TTL,
        FAMILY_CACHE_FILE, FamilyCacheInfo, FontListCacheInfo, VariableCacheInfo,
        default_cache_root, expires_at, now_unix, parse_max_age, wait_for_lock,
    },
    error::{FontSourceError, Result},
    package::woff2_to_ttf,
    query::FontQuery,
    responses::{FontFile, FontSourceFamily, FontSourceVariable},
};

const FONTSOURCE_API: &str = "https://api.fontsource.org/";

const FONTSOURCE_FONT_URL_PATH: &str = "v1/fonts/";
const FONTSOURCE_VARIABLE_URL_PATH: &str = "v1/variable/";
const FONTSOURCE_AXIS_REGISTRY_PATH: &str = "v1/axis-registry";
const FONTSOURCE_FONT_LIST_PATH: &str = "fontlist?family";

/// A client for downloading (and caching) font files from Fontsource.
#[cfg_attr(
    feature = "pyo3",
    pyclass(module = "fontsource_downloader", from_py_object)
)]
#[derive(Clone)]
pub struct FontSourceClient {
    client: Client,
    pub(crate) cache_dir: PathBuf,
}

#[cfg(feature = "pyo3")]
#[cfg_attr(feature = "pyo3", pymethods)]
impl FontSourceClient {
    /// Create a new ``FontSourceClient`` with an optional cache root directory.
    ///
    /// If ``cache_root`` is not provided, a default cache directory will be used.
    /// The default cache directory is a platform-specific location based on
    /// this package's name (and author on some platforms).
    ///
    /// Throws an ``OSError`` if the client fails to initialize the (native) TLS backend.
    #[new]
    #[pyo3(
        signature = (cache_root=None),
        text_signature = "(cache_root: Path | None = None) -> FontSourceClient"
    )]
    pub fn new_py(cache_root: Option<PathBuf>) -> PyResult<Self> {
        Self::with_cache_root(cache_root.unwrap_or_else(default_cache_root)).map_err(PyErr::from)
    }

    /// Asynchronously download a font file matching the given query.
    ///
    /// The :py:attr:`FontQuery.subset` field may be overridden with
    /// the family's default subset if the requested subset is
    /// not available for the `FontQuery.family`.
    ///
    /// Returns the ``list[Path]`` to the downloaded font files.
    ///
    /// Throws an exception if the font could not be downloaded and/or
    /// the query is somehow invalid.
    ///
    /// This method automatically uses cached metadata and font files when available.
    /// To configure the cache location, pass a ``Path`` to the ``FontSourceClient``
    /// constructor.
    #[pyo3(
        name = "download_font",
        text_signature = "(query: FontQuery) -> list[Path]",
        signature = (query),
    )]
    pub fn download_font_py<'py>(
        &self,
        py: Python<'py>,
        query: FontQuery,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.download_font(&query).await.map_err(PyErr::from)
        })
    }

    /// Get the cached list of font families.
    ///
    /// Returns an error if
    ///
    /// - the cache was not previously populated with
    ///   ``FontSourceClient.download_font()``
    /// - the cached JSON file was modified by external actors in a
    ///   way that causes deserialization errors.
    #[pyo3(name = "font_list_cache_info")]
    pub fn font_list_cache_info_py(&self) -> PyResult<FontListCacheInfo> {
        self.font_list_cache_info().map_err(PyErr::from)
    }

    /// Get the cache info for the specified font family.
    ///
    /// Returns an error if
    ///
    /// - the cache was not previously populated with
    ///   ``FontSourceClient.download_font()``
    /// - the cached JSON file was modified by external actors in a
    ///   way that causes deserialization errors.
    #[pyo3(
        name = "family_cache_info",
        text_signature = "(id: str) -> FamilyCacheInfo",
        signature = (id),
    )]
    pub fn family_cache_info_py(&self, id: &str) -> PyResult<FamilyCacheInfo> {
        self.family_cache_info(id).map_err(PyErr::from)
    }

    /// Get the cache info for the specified font family's variable font axes.
    ///
    /// Returns an error if
    ///
    /// - the cache was not previously populated
    /// - the cached JSON file was modified by external actors in a
    ///   way that causes deserialization errors.
    #[pyo3(
        name = "variable_cache_info",
        text_signature = "(id: str) -> VariableCacheInfo",
        signature = (id),
    )]
    pub fn variable_cache_info_py(&self, id: &str) -> PyResult<VariableCacheInfo> {
        self.variable_cache_info(id).map_err(PyErr::from)
    }

    /// Asynchronously fetch the variable font axes metadata for the given font family.
    #[pyo3(
        name = "variable_metadata",
        text_signature = "(family: str) -> FontSourceVariable",
        signature = (family),
    )]
    pub fn variable_metadata_py<'py>(
        &self,
        py: Python<'py>,
        family: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.variable_metadata(&family).await.map_err(PyErr::from)
        })
    }

    /// Asynchronously get a whole font family at a fixed version of its Fontsource package.
    ///
    /// Returns the ``Path`` to the font's directory in the cache. It has a stylesheet
    /// (``<id>.css``), the files that it names (``files/``) and the font's ``LICENSE``.
    ///
    /// This is the variable font, if the family has one. Otherwise it is the static font in
    /// its regular and bold weights. A cached font needs no network.
    #[pyo3(
        name = "whole_font",
        text_signature = "(family: str, version: str) -> Path",
        signature = (family, version),
    )]
    pub fn whole_font_py<'py>(
        &self,
        py: Python<'py>,
        family: String,
        version: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.whole_font(&family, &version)
                .await
                .map_err(PyErr::from)
        })
    }

    /// Asynchronously get a whole static font at a fixed version of its Fontsource package.
    ///
    /// This is like :meth:`whole_font()`, but never the variable font: it has the regular and
    /// the bold weight, upright and italic, as far as the family has them. Its directory is
    /// another one. The files are ``woff2`` files.
    #[pyo3(
        name = "whole_static_font",
        text_signature = "(family: str, version: str) -> Path",
        signature = (family, version),
    )]
    pub fn whole_static_font_py<'py>(
        &self,
        py: Python<'py>,
        family: String,
        version: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.whole_static_font(&family, &version)
                .await
                .map_err(PyErr::from)
        })
    }

    /// Asynchronously get the newest version of a static font, for ``whole_static_font()``.
    #[pyo3(
        name = "newest_static_version",
        text_signature = "(family: str) -> str",
        signature = (family),
    )]
    pub fn newest_static_version_py<'py>(
        &self,
        py: Python<'py>,
        family: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.newest_static_version(&family)
                .await
                .map_err(PyErr::from)
        })
    }

    /// Asynchronously get the newest version of a font family, for ``whole_font()``.
    #[pyo3(
        name = "newest_version",
        text_signature = "(family: str) -> str",
        signature = (family),
    )]
    pub fn newest_version_py<'py>(
        &self,
        py: Python<'py>,
        family: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.newest_version(&family).await.map_err(PyErr::from)
        })
    }

    /// Generate CDN-based CSS for the requested `FontQuery` and return it as a string.
    #[pyo3(
        name = "css",
        text_signature = "(query: FontQuery) -> str",
        signature = (query),
    )]
    pub fn css_py<'py>(&self, py: Python<'py>, query: FontQuery) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.css(&query).await.map_err(PyErr::from)
        })
    }

    /// Generate self-hosted CSS for the requested ``query``.
    ///
    /// If ``dest`` directory is given, the font files will be downloaded into the cache
    /// (if necessary) and copied into a subdirectory named for the family ID.
    ///
    /// The returned CSS will use relative URLs appended to the given ``relative_url_prefix``.
    #[pyo3(
        name = "css_self_hosted",
        text_signature = "(query: FontQuery, relative_url_prefix: str, dest: Optional[Path]) -> str",
        signature = (query, relative_url_prefix, dest=None),
    )]
    pub fn css_self_hosted_py<'py>(
        &self,
        py: Python<'py>,
        query: FontQuery,
        relative_url_prefix: String,
        dest: Option<PathBuf>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let this = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            this.css_self_hosted(&query, relative_url_prefix.as_str(), dest.as_deref())
                .await
                .map_err(PyErr::from)
        })
    }
}

impl FontSourceClient {
    /// Create a new ``FontSourceClient`` with a default cache root directory.
    ///
    /// The default cache directory is a platform-specific location based on
    /// this package's name (and author on some platforms).
    ///
    /// Returns an `FontSourceError` if the client fails to initialize the TLS backend.
    pub fn new() -> Result<Self> {
        Self::with_cache_root(default_cache_root())
    }

    /// Create a new [`FontSourceClient`] using the given `cache_root` directory.
    ///
    /// Returns an [`FontSourceError`] if the client fails to initialize the TLS backend.
    pub fn with_cache_root<P: AsRef<Path>>(cache_root: P) -> Result<Self> {
        Ok(Self {
            client: ClientBuilder::new()
                .user_agent(concat!("fontsource-downloader/", env!("CARGO_PKG_VERSION")))
                // A network that swallows requests is as good as none.
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| FontSourceError::ClientBuildFailed { source: e })?,
            cache_dir: cache_root.as_ref().to_path_buf(),
        })
    }

    /// Asynchronously download font file(s) matching the given query.
    ///
    /// The [`FontQuery::subsets`] value may be overridden with
    /// the family's default subset if the requested subsets are
    /// not available for the [`FontQuery::family`].
    ///
    /// Returns the paths to the downloaded font files.
    /// Returns a [`FontSourceError`] if the font could
    /// not be downloaded and/or the query is somehow invalid.
    ///
    /// Fontsource has `woff2` files only. A `ttf` file is made from that, and `woff`
    /// is not available. A few fonts have PostScript outlines, and then the `ttf` file is
    /// an OpenType font with those.
    ///
    /// This method automatically uses cached metadata and font files when available.
    /// To configure the cache location, instantiate the client with
    /// [`FontSourceClient::with_cache_root()`] constructor.
    pub async fn download_font(&self, query: &FontQuery) -> Result<Vec<PathBuf>> {
        let family = self.load_family_metadata(query.family()).await?;
        if query.is_variable() {
            if !family.is_variable() {
                return Err(FontSourceError::VariableFontNotSupported {
                    family: query.family().to_string(),
                });
            }
            let var_meta = self.load_variable_metadata(query.family()).await?;
            return self.download_variable_font(&family, &var_meta, query).await;
        }
        let subsets = family.get_variant_subsets(query)?;

        let family_cache_dir = self.family_cache_dir(&family.id);
        fs::create_dir_all(&family_cache_dir).map_err(|source| {
            FontSourceError::CreateFontCacheDirFailed {
                path: family_cache_dir.display().to_string(),
                source,
            }
        })?;
        let mut download_tasks = JoinSet::new();
        for ((weight, style, subset), urls) in &subsets {
            for (file_type, file) in urls.files(&query.file_type) {
                let file_name = format!("{subset}-{weight}-{style}.{}", file_type.extension());
                let font_path = family_cache_dir.join(&file_name);
                let client = self.clone();
                log::debug!("Downloading font file: {}/{file_name}", family.id);
                download_tasks.spawn(async move {
                    client.download_font_file(&font_path, &file).await?;
                    Ok(font_path)
                });
            }
        }
        if download_tasks.is_empty() {
            return Err(query.file_type_not_available());
        }
        Self::collect_concurrent_tasks(&mut download_tasks, "downloading requested font files")
            .await
    }

    async fn download_variable_font(
        &self,
        family: &FontSourceFamily,
        var_meta: &FontSourceVariable,
        query: &FontQuery,
    ) -> Result<Vec<PathBuf>> {
        query.validate_variable_file_type()?;
        var_meta.validate_query_axes(&family.family, query)?;

        let mut subsets = query.filter_subsets(&family.subsets);
        if subsets.is_empty() {
            subsets.push(&family.default_subset);
        }

        let filtered_styles = query.filter_styles(&family.styles);
        let styles: Vec<&str> = if filtered_styles.is_empty() {
            vec!["normal"]
        } else {
            filtered_styles.into_iter().map(|s| s.as_str()).collect()
        };

        let axis_registry = if query.requires_axis_registry() {
            Some(self.load_axis_registry().await?)
        } else {
            None
        };
        let axis =
            var_meta.variable_resource_axis(&family.family, query, axis_registry.as_ref())?;

        let family_cache_dir = self.family_cache_dir(&family.id);
        fs::create_dir_all(&family_cache_dir).map_err(|source| {
            FontSourceError::CreateFontCacheDirFailed {
                path: family_cache_dir.display().to_string(),
                source,
            }
        })?;

        let mut download_tasks = JoinSet::new();
        for subset in &subsets {
            for style in &styles {
                let file_name = format!("{subset}-{axis}-{style}.woff2");
                let font_path = family_cache_dir.join(&file_name);
                let file = FontFile::Listed(family.variable_url(&file_name));
                let client = self.clone();
                log::debug!("Downloading variable font file: {}/{file_name}", family.id);
                download_tasks.spawn(async move {
                    client.download_font_file(&font_path, &file).await?;
                    Ok(font_path)
                });
            }
        }

        Self::collect_concurrent_tasks(
            &mut download_tasks,
            "downloading requested variable font files",
        )
        .await
    }

    pub(crate) async fn collect_concurrent_tasks<T: 'static>(
        tasks: &mut JoinSet<Result<T>>,
        task: &'static str,
    ) -> Result<Vec<T>> {
        let mut result = vec![];
        while let Some(joined) = tasks.join_next().await {
            let item = joined
                .map_err(|source| FontSourceError::ConcurrentTaskFailed { task, source })??;
            result.push(item);
        }
        Ok(result)
    }

    /// Download a file to a path in the cache, unless it is there.
    pub(crate) async fn download_font_file(&self, font_path: &Path, file: &FontFile) -> Result<()> {
        // Cheap pre-lock fast path: if the file already exists, skip locking entirely.
        if font_path.exists() {
            return Ok(());
        }

        // Acquire a lock before writing the font file so concurrent processes
        // don't race to download and overwrite the same file.
        let lock_path = font_path.with_extension(CACHE_LOCK_EXT);
        let lock_file = wait_for_lock(lock_path.clone()).await?;

        // Re-check inside the lock: another process may have written the file
        // while we were waiting.
        if !font_path.exists() {
            let mut bytes = self.download(file.url()).await?;
            if let FontFile::FromWoff2(url) = file {
                bytes = woff2_to_ttf(&bytes)
                    .ok_or_else(|| FontSourceError::FontConversionFailed { url: url.clone() })?;
            }
            write_whole(font_path, &bytes)?;
        }
        lock_file
            .unlock()
            .map_err(|source| FontSourceError::CacheLockPoisoned {
                path: lock_path,
                source,
            })?;
        Ok(())
    }

    /// The content of a file on the CDN.
    pub(crate) async fn download(&self, url: &str) -> Result<Vec<u8>> {
        let failed = |source| FontSourceError::FontDownloadFailed {
            url: url.to_string(),
            source,
        };
        let response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failed)?;
        Ok(response.bytes().await.map_err(failed)?.into())
    }

    /// Request a JSON document from Fontsource's API.
    ///
    /// Returns when it expires, as a Unix timestamp, and the document.
    async fn fetch_json<T: DeserializeOwned>(
        &self,
        path: &str,
        request: String,
        task: &'static str,
    ) -> Result<(u64, T)> {
        let url = base_url(FONTSOURCE_API) + path;
        let response = match self
            .client
            .get(&url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(response) => response,
            Err(source) => return Err(FontSourceError::MetadataRequestFailed { request, source }),
        };
        let ttl = parse_max_age(response.headers().get(reqwest::header::CACHE_CONTROL))
            .unwrap_or(DEFAULT_METADATA_TTL);
        let text = response
            .text()
            .await
            .map_err(|source| FontSourceError::MetadataDecodeFailed { request, source })?;
        let document = serde_json::from_str(&text)
            .map_err(|source| FontSourceError::ParseResponseFailed { task, source })?;
        Ok((expires_at(ttl), document))
    }

    /// Load the metadata for a given font family and return it
    async fn load_family_metadata(&self, family: &str) -> Result<FontSourceFamily> {
        let Some(fam_id) = self.load_font_list_families(family).await? else {
            return Err(FontSourceError::FontFamilyNotFound {
                family: family.trim().to_string(),
            });
        };

        let cached = self.family_cache_info(&fam_id).ok();
        if let Some(cached) = cached.as_ref().filter(|c| c.expiration > now_unix()) {
            return Ok(cached.family.clone());
        }
        let fetched = self
            .fetch_json(
                &format!("{FONTSOURCE_FONT_URL_PATH}{fam_id}"),
                format!("getting metadata about the font {family}"),
                "getting font metadata",
            )
            .await;
        let (expiration, family) = match fetched {
            Ok(fetched) => fetched,
            Err(err) => return expired_or(err, cached.map(|cached| cached.family)),
        };
        let cache_payload = FamilyCacheInfo { expiration, family };
        let family_cache_path = self.family_cache_dir(&fam_id).join(FAMILY_CACHE_FILE);
        self.write_cache_json_locked(&family_cache_path, &cache_payload)?;

        Ok(cache_payload.family)
    }

    /// Asynchronously fetch the variable font axes metadata for the given font family.
    ///
    /// Accepts a font family display name (e.g. "Inter") or a family name recognized by Fontsource.
    ///
    /// Returns a [`FontSourceError`] if the family is not found, does not support variable fonts,
    /// or if the request fails.
    pub async fn variable_metadata(&self, family: &str) -> Result<FontSourceVariable> {
        self.load_variable_metadata(family).await
    }

    /// Load the variable font axes metadata for a given font family and return it.
    async fn load_variable_metadata(&self, family: &str) -> Result<FontSourceVariable> {
        let family_metadata = self.load_family_metadata(family).await?;
        if !family_metadata.is_variable() {
            return Err(FontSourceError::VariableFontNotSupported {
                family: family.trim().to_string(),
            });
        }
        let fam_id = &family_metadata.id;

        let cached = self.variable_cache_info(fam_id).ok();
        if let Some(cached) = cached.as_ref().filter(|c| c.expiration > now_unix()) {
            return Ok(cached.variable.clone());
        }
        let fetched = self
            .fetch_json(
                &format!("{FONTSOURCE_VARIABLE_URL_PATH}{fam_id}"),
                format!("getting variable axes metadata about the font {family}"),
                "getting font variable metadata",
            )
            .await;
        let (expiration, variable) = match fetched {
            Ok(fetched) => fetched,
            Err(err) => return expired_or(err, cached.map(|cached| cached.variable)),
        };
        let cache_payload = VariableCacheInfo {
            expiration,
            variable,
        };
        self.write_cache_json_locked(&self.variable_cache_path(fam_id), &cache_payload)?;

        Ok(cache_payload.variable)
    }

    async fn load_axis_registry(&self) -> Result<HashSet<String>> {
        let cache_path = self.cache_dir.join(AXIS_REGISTRY_CACHE_FILE);
        let cached = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AxisRegistryCacheInfo>(&raw).ok());
        if let Some(cached) = cached.as_ref().filter(|c| c.expiration > now_unix()) {
            return Ok(cached.axes.clone());
        }
        let fetched = self
            .fetch_json::<HashMap<String, serde_json::Value>>(
                FONTSOURCE_AXIS_REGISTRY_PATH,
                "getting the variable font axis registry".to_string(),
                "getting the variable font axis registry",
            )
            .await;
        let (expiration, registry) = match fetched {
            Ok(fetched) => fetched,
            Err(err) => return expired_or(err, cached.map(|cached| cached.axes)),
        };
        let cache_payload = AxisRegistryCacheInfo {
            expiration,
            axes: registry
                .into_keys()
                .map(|axis| axis.to_lowercase())
                .collect(),
        };
        self.write_cache_json_locked(&cache_path, &cache_payload)?;
        Ok(cache_payload.axes)
    }

    /// Load the list of font families and return the ID corresponding to the given `family` name.
    async fn load_font_list_families(&self, family: &str) -> Result<Option<String>> {
        let id_of = |list: &FontListCacheInfo| list.get_id_for_family(family).map(str::to_string);
        let cached = self.font_list_cache_info().ok();
        if let Some(cached) = cached.as_ref().filter(|c| c.expiration > now_unix()) {
            return Ok(id_of(cached));
        }
        let fetched = self
            .fetch_json(
                FONTSOURCE_FONT_LIST_PATH,
                "getting the supported list of font families".to_string(),
                "getting list of font families",
            )
            .await;
        let (expiration, families) = match fetched {
            Ok(fetched) => fetched,
            Err(err) => return expired_or(err, cached.as_ref().and_then(id_of).map(Some)),
        };
        let cache_file = FontListCacheInfo {
            expiration,
            families,
        };
        self.write_cache_json_locked(&self.font_list_cache_path(), &cache_file)?;

        Ok(id_of(&cache_file))
    }

    /// Generate CDN-based CSS for the given font `query`.
    ///
    /// This does not download any fonts, but the requested family's metadata
    /// will be fetched if the cached metadata is expired or not present.
    ///
    /// The CSS links to `woff2` files if the CDN has none of the requested file types.
    ///
    /// Use [`FontSourceClient::css_self_hosted()`] if you intend to self-host fonts
    /// from the site's static resources.
    pub async fn css(&self, query: &FontQuery) -> Result<String> {
        let family = self.load_family_metadata(query.family()).await?;
        if query.is_variable() {
            let var_meta = self.load_variable_metadata(query.family()).await?;
            query.validate_variable_file_type()?;
            var_meta.validate_query_axes(&family.family, query)?;
            let axis_registry = if query.requires_axis_registry() {
                Some(self.load_axis_registry().await?)
            } else {
                None
            };
            return family
                .to_variable_css(query, &var_meta, axis_registry.as_ref(), None)
                .await;
        }
        family.to_css(query, None).await
    }

    /// Return the configured cache root directory for this client.
    ///
    /// Useful for clients that use the default platform-specific cache directory.
    pub fn cache_root(&self) -> PathBuf {
        self.cache_dir.clone()
    }

    /// Generate self-hosted CSS for the given font `query`
    /// and copy font files into the `dest` directory.
    ///
    /// This ensures any missing files required for the requested variants are
    /// downloaded into the client's cache directory. The cached font files are then
    /// copied under `dest` in a subdirectory named for the family ID.
    ///
    /// When done, the returned string is the CSS `@font-face` rules where
    /// URLs are relative paths rooted in the given `dest` path. The copied font
    /// files in `dest` are organized in subdirectories by family ID
    /// (e.g. `dest/roboto/latin-400-normal.ttf`).
    pub async fn css_self_hosted(
        &self,
        query: &FontQuery,
        relative_url_prefix: &str,
        dest: Option<&Path>,
    ) -> Result<String> {
        let family = self.load_family_metadata(query.family()).await?;
        if query.is_variable() {
            let var_meta = self.load_variable_metadata(query.family()).await?;
            query.validate_variable_file_type()?;
            var_meta.validate_query_axes(&family.family, query)?;
            let axis_registry = if query.requires_axis_registry() {
                Some(self.load_axis_registry().await?)
            } else {
                None
            };
            return family
                .to_variable_css(
                    query,
                    &var_meta,
                    axis_registry.as_ref(),
                    Some((self, Path::new(relative_url_prefix), dest)),
                )
                .await;
        }
        family
            .to_css(query, Some((self, Path::new(relative_url_prefix), dest)))
            .await
    }
}

/// The base of a URL: in tests, the mock server.
pub(crate) fn base_url(base: &str) -> String {
    #[cfg(not(test))]
    return base.to_string();
    #[cfg(test)]
    #[allow(clippy::unwrap_used, reason = "tests should panic on missing env var")]
    {
        let path = base.splitn(4, '/').nth(3).unwrap();
        std::env::var("FONTSOURCE_API").unwrap() + path
    }
}

/// The extension of files that are being written.
pub(crate) const PARTIAL_EXT: &str = "part";

/// A name for a file while it is written, another one each time.
///
/// A download that is cancelled frees its lock, but a task of it may still write on
/// another thread, next to the one that has the lock then.
fn partial_path(path: &Path) -> PathBuf {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}-{count}.{PARTIAL_EXT}", std::process::id()))
}

/// Write a file that appears complete, for those who look for it without a lock.
pub(crate) fn write_whole(path: &Path, content: &[u8]) -> Result<()> {
    let partial = partial_path(path);
    fs::write(&partial, content)
        .and_then(|()| fs::rename(&partial, path))
        .map_err(|source| {
            let _ = fs::remove_file(&partial);
            FontSourceError::WriteFileFailed {
                path: path.display().to_string(),
                source,
            }
        })
}

/// The expired copy of what a request failed to get, or the request's error.
///
/// What is cached works without a network, and while Fontsource is down.
fn expired_or<T>(err: FontSourceError, expired: Option<T>) -> Result<T> {
    match expired {
        Some(expired) => {
            log::warn!("{err}; using the expired metadata in the cache");
            Ok(expired)
        }
        None => Err(err),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;
    use crate::query::{FontFileType, QueryBuilder, Weight};

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Load the static font-list asset, substituting `{{TTF_URL}}` with `url`.
    fn font_list_json() -> String {
        include_str!("../tests/assets/font_list.json").to_string()
    }

    /// Load the static family-metadata asset, substituting `{{TTF_URL}}` with `url`.
    fn family_metadata_json(ttf_url: &str) -> String {
        include_str!("../tests/assets/family_metadata.json").replace("{{TTF_URL}}", ttf_url)
    }

    fn variable_family_metadata_json() -> &'static str {
        r#"{
            "id": "test-family",
            "family": "Test Family",
            "subsets": ["cyrillic"],
            "weights": [400],
            "styles": ["italic"],
            "defSubset": "latin",
            "variable": true,
            "variants": {}
        }"#
    }

    /// Build a client whose `FONTSOURCE_API` env-var points at the mockito server.
    fn client_for(server: &mockito::Server, tmp: &tempfile::TempDir) -> FontSourceClient {
        unsafe {
            std::env::set_var("FONTSOURCE_API", server.url() + "/");
        }
        FontSourceClient::with_cache_root(tmp.path()).unwrap()
    }

    // ── basic sanity ─────────────────────────────────────────────────────────

    #[test]
    fn default_cache_dir() {
        let client = FontSourceClient::new().unwrap();
        let default_cache = default_cache_root();
        assert_eq!(client.cache_dir, default_cache);
    }

    /// A cancelled download may still write when the next one has the lock.
    #[test]
    fn writers_never_share_a_partial_file() {
        let path = Path::new("files/a.woff2");
        let (one, two) = (partial_path(path), partial_path(path));
        assert_ne!(one, two);
        assert_eq!(one.parent(), path.parent());
    }

    /// A write that fails leaves nothing behind.
    #[test]
    fn failed_write_removes_its_partial_file() {
        let tmp = tempfile::tempdir().unwrap();
        // A file cannot replace a directory with something in it.
        let path = tmp.path().join("taken");
        fs::create_dir_all(path.join("x")).unwrap();

        assert!(write_whole(&path, b"new").is_err());

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    // ── font-list errors ─────────────────────────────────────────────────────

    /// `load_font_list_families` → HTTP transport error (server hangs up).
    #[tokio::test]
    async fn font_list_request_failed() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(503)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::MetadataRequestFailed { .. }),
            "expected MetadataRequestFailed, got {err:?}"
        );
    }

    /// `load_font_list_families` → response body is not valid JSON.
    #[tokio::test]
    async fn font_list_parse_failed() {
        let mut server = mockito::Server::new_async().await;
        // fontlist endpoint returns garbage
        let _m = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body("not json at all")
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(
                err,
                FontSourceError::ParseResponseFailed {
                    task: "getting list of font families",
                    ..
                }
            ),
            "expected ParseResponseFailed, got {err:?}"
        );
    }

    /// `load_font_list_families` → writing the cache file fails because the
    /// cache directory is read-only (simulated by using a non-writable path).
    #[tokio::test]
    async fn font_list_cache_write_failed() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("FONTSOURCE_API", server.url() + "/");
        }
        let client = FontSourceClient::with_cache_root(tmp.path()).unwrap();
        // Force write failure for font-list cache by making the target path a directory.
        std::fs::create_dir_all(client.font_list_cache_path()).unwrap();
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::WriteFileFailed { .. }),
            "expected WriteFileFailed, got {err:?}"
        );
    }

    // ── family-not-found error ────────────────────────────────────────────────

    /// `load_family_metadata` → family name has no match in the font list.
    #[tokio::test]
    async fn family_not_found() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Nonexistent Font").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::FontFamilyNotFound { .. }),
            "expected FontFamilyNotFound, got {err:?}"
        );
    }

    // ── family-metadata errors ────────────────────────────────────────────────

    /// `load_family_metadata` → family-detail HTTP request fails.
    #[tokio::test]
    async fn family_metadata_request_failed() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _metadata = server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(500)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::MetadataRequestFailed { .. }),
            "expected MetadataRequestFailed, got {err:?}"
        );
    }

    /// `load_family_metadata` → family-detail response body is not valid JSON.
    #[tokio::test]
    async fn family_metadata_parse_failed() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _metadata = server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(200)
            .with_body("not json")
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(
                err,
                FontSourceError::ParseResponseFailed {
                    task: "getting font metadata",
                    ..
                }
            ),
            "expected ParseResponseFailed (font metadata), got {err:?}"
        );
    }

    // ── weight / style / subset validation errors ─────────────────────────────

    async fn setup_mocks_for_download(server: &mut mockito::Server, ttf_url: &str) {
        server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(200)
            .with_body(family_metadata_json(ttf_url))
            .create_async()
            .await;
    }

    /// `download_font` → requested weight is not available.
    #[tokio::test]
    async fn weight_not_available() {
        let mut server = mockito::Server::new_async().await;
        setup_mocks_for_download(&mut server, "http://example.com/dummy.ttf").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_weight(Weight::Bold) // only 400 in the asset
            .build();
        let Err(FontSourceError::FontVariantNotAvailable {
            family: _,
            field,
            requested_value,
        }) = client.download_font(&query).await
        else {
            panic!("expected FontVariantNotAvailable");
        };
        assert_eq!(field, "weight");
        assert_eq!(requested_value.as_str(), "700");
    }

    /// `download_font` → requested style is not available.
    #[tokio::test]
    async fn style_not_available() {
        let mut server = mockito::Server::new_async().await;
        setup_mocks_for_download(&mut server, "http://example.com/dummy.ttf").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_style("italic") // only "normal" in the asset
            .build();
        let Err(FontSourceError::FontVariantNotAvailable {
            family: _,
            field,
            requested_value,
        }) = client.download_font(&query).await
        else {
            panic!("expected FontVariantNotAvailable");
        };
        assert_eq!(field, "style");
        assert_eq!(requested_value.as_str(), "italic");
    }

    /// `download_font` -> requesting only unavailable file formats returns an error.
    #[tokio::test]
    async fn format_not_available() {
        let mut server = mockito::Server::new_async().await;
        // Fixture metadata currently only provides `ttf` URLs.
        setup_mocks_for_download(&mut server, "http://example.com/dummy.ttf").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_file_type(FontFileType::Woff)
            .build();
        let Err(FontSourceError::FontVariantNotAvailable {
            family,
            field,
            requested_value,
        }) = client.download_font(&query).await
        else {
            panic!("expected FontVariantNotAvailable");
        };
        assert_eq!(family, "Test Family");
        assert_eq!(field, "file_type");
        assert_eq!(requested_value.as_str(), "woff");
    }

    /// `download_font` → font cache dir cannot be created (cache_dir is a file).
    #[tokio::test]
    async fn create_cache_dir_failed() {
        let mut server = mockito::Server::new_async().await;
        let ttf_url = format!("{}/dummy.ttf", server.url());
        // Keep font-list ID different from metadata ID so metadata caching succeeds
        // at one path while download_font() tries creating another blocked path.
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(r#"{"cache-safe-id":"Test Family"}"#)
            .create_async()
            .await;
        let metadata = format!(
            r#"{{
                "id": "blocked-id",
                "family": "Test Family",
                "subsets": ["latin"],
                "weights": [400],
                "styles": ["normal"],
                "defSubset": "latin",
                "variants": {{
                    "400": {{
                        "normal": {{
                            "latin": {{ "url": {{ "ttf": "{ttf_url}" }} }}
                        }}
                    }}
                }}
            }}"#
        );
        let _metadata = server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(200)
            .with_body(metadata)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let families_root = tmp.path().join("families");
        std::fs::create_dir_all(&families_root).unwrap();
        // Block the exact directory download_font() will try to create.
        std::fs::write(families_root.join("blocked-id"), b"").unwrap();
        unsafe {
            std::env::set_var("FONTSOURCE_API", server.url() + "/");
        }
        let client = FontSourceClient::with_cache_root(tmp.path()).unwrap();
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::CreateFontCacheDirFailed { .. }),
            "expected CreateFontCacheDirFailed, got {err:?}"
        );
    }

    /// `download_font` → font TTF download fails (server returns 404).
    #[tokio::test]
    async fn font_download_failed() {
        let mut server = mockito::Server::new_async().await;
        let ttf_url = format!("{}/dummy.ttf", server.url());
        setup_mocks_for_download(&mut server, &ttf_url).await;
        // TTF endpoint returns 404
        let _ttf = server
            .mock("GET", "/dummy.ttf")
            .with_status(404)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        let err = client.download_font(&query).await.unwrap_err();
        assert!(
            matches!(err, FontSourceError::FontDownloadFailed { .. }),
            "expected FontDownloadFailed, got {err:?}"
        );
    }

    /// The family's metadata with a `woff2` file only, as Fontsource has it since 2026-12-30.
    fn woff2_metadata_json(url: &str) -> String {
        family_metadata_json(url).replace(r#""ttf""#, r#""woff2""#)
    }

    async fn setup_woff2_mocks(server: &mut mockito::Server, body: &[u8]) {
        let url = format!("{}/latin-400-normal.woff2", server.url());
        for (path, body) in [
            ("fontlist", font_list_json().into_bytes()),
            ("v1/fonts", woff2_metadata_json(&url).into_bytes()),
            ("latin-400-normal.woff2", body.to_vec()),
        ] {
            server
                .mock("GET", mockito::Matcher::Regex(path.to_string()))
                .with_body(body)
                .create_async()
                .await;
        }
    }

    /// A `ttf` that the metadata does not list is made from the `woff2`.
    #[tokio::test]
    async fn unlisted_ttf_is_made_from_woff2() {
        let mut server = mockito::Server::new_async().await;
        setup_woff2_mocks(
            &mut server,
            include_bytes!("../tests/assets/test-family.woff2"),
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();

        let paths = client.download_font(&query).await.unwrap();

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("latin-400-normal.ttf"));
        let font = std::fs::read(&paths[0]).unwrap();
        assert!(font.starts_with(&[0, 1, 0, 0]), "not a TrueType font");

        let dest = tmp.path().join("site");
        let css = client
            .css_self_hosted(&query, "", Some(&dest))
            .await
            .unwrap();
        assert!(css.contains(r#"url("test-family/latin-400-normal.ttf") format("truetype")"#));
        assert_eq!(
            std::fs::read(dest.join("test-family/latin-400-normal.ttf")).unwrap(),
            font
        );
    }

    /// Two files of one font share a lock: waiting for it must not stop the thread
    /// that the other download runs on.
    #[tokio::test(flavor = "current_thread")]
    async fn two_types_at_once_on_one_thread() {
        let mut server = mockito::Server::new_async().await;
        setup_woff2_mocks(
            &mut server,
            include_bytes!("../tests/assets/test-family.woff2"),
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_file_type(FontFileType::Woff2)
            .with_file_type(FontFileType::Ttf)
            .build();

        assert_eq!(client.download_font(&query).await.unwrap().len(), 2);
    }

    /// The CDN has no `ttf` to link to, so the CSS links to the `woff2`.
    #[tokio::test]
    async fn css_of_an_unlisted_ttf_links_to_woff2() {
        let mut server = mockito::Server::new_async().await;
        setup_woff2_mocks(&mut server, b"").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);

        let css = client
            .css(&QueryBuilder::new("Test Family").build())
            .await
            .unwrap();

        assert!(
            css.contains(r#"latin-400-normal.woff2") format("woff2");"#),
            "{css}"
        );
    }

    /// A file that is no font is an error, and is not cached.
    #[tokio::test]
    async fn broken_woff2_is_not_cached() {
        let mut server = mockito::Server::new_async().await;
        setup_woff2_mocks(&mut server, b"<html>not a font</html>").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();

        for _ in 0..2 {
            let err = client.download_font(&query).await.unwrap_err();
            assert!(
                matches!(err, FontSourceError::FontConversionFailed { .. }),
                "expected FontConversionFailed, got {err:?}"
            );
        }
    }

    /// `woff` cannot be made from `woff2`, so it stays an error.
    #[tokio::test]
    async fn unlisted_woff_is_an_error() {
        let mut server = mockito::Server::new_async().await;
        setup_woff2_mocks(&mut server, b"").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_file_type(FontFileType::Woff)
            .build();

        for err in [
            client.download_font(&query).await.unwrap_err(),
            client.css_self_hosted(&query, "", None).await.unwrap_err(),
        ] {
            assert!(
                matches!(
                    err,
                    FontSourceError::FontVariantNotAvailable {
                        field: "file_type",
                        ..
                    }
                ),
                "expected FontVariantNotAvailable, got {err:?}"
            );
        }
    }

    /// Variable fonts come from the version that the metadata is about.
    #[tokio::test]
    async fn variable_fonts_use_the_metadata_version() {
        for (packages, expected) in [
            (
                r#""packages": {"static": "6.0.0", "variable": "6.0.1"},"#,
                "6.0.1",
            ),
            (r#""packages": {"static": "6.0.0"},"#, "latest"),
            ("", "latest"),
        ] {
            let mut server = mockito::Server::new_async().await;
            let family = variable_family_metadata_json().replacen('{', &format!("{{{packages}"), 1);
            for (path, body) in [
                ("fontlist", font_list_json()),
                ("v1/fonts", family),
                (
                    "v1/variable",
                    include_str!("../tests/assets/variable_metadata.json").to_string(),
                ),
            ] {
                server
                    .mock("GET", mockito::Matcher::Regex(path.to_string()))
                    .with_body(body)
                    .create_async()
                    .await;
            }
            let tmp = tempfile::tempdir().unwrap();
            let client = client_for(&server, &tmp);
            let query = QueryBuilder::new("Test Family").with_variable(true).build();
            // The second time, the metadata comes from the cache.
            for _ in 0..2 {
                let css = client.css(&query).await.unwrap();
                let url = format!("fonts/test-family:vf@{expected}/latin-wght-normal.woff2");
                assert!(css.contains(&url), "no {url} in {css}");
            }
        }
    }

    /// `download_font` → font subset present in `variants` key is absent for the
    /// requested (valid) subset — triggers `FontSubsetNotAvailable`.
    ///
    /// We do this by providing a family where `subsets` lists an extra entry
    /// ("cyrillic") but `variants` has no matching subtree.
    #[tokio::test]
    async fn subset_not_available_in_variants() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        // Family declares "cyrillic" in subsets, but variants only has "latin".
        let metadata = r#"{
            "id": "test-family",
            "family": "Test Family",
            "subsets": ["latin", "cyrillic"],
            "weights": [400],
            "styles": ["normal"],
            "defSubset": "latin",
            "variants": {
                "400": {
                    "normal": {
                        "latin": { "url": { "ttf": "http://example.com/dummy.ttf" } }
                    }
                }
            }
        }"#;
        let _metadata_mock = server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(200)
            .with_body(metadata)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_subset("cyrillic")
            .build();
        let Err(FontSourceError::FontVariantNotAvailable {
            family: _,
            field,
            requested_value,
        }) = client.download_font(&query).await
        else {
            panic!("expected FontVariantNotAvailable");
        };
        assert_eq!(field, "subset");
        assert_eq!(requested_value.as_str(), "cyrillic");
    }

    /// Second call to `download_font` for the same font returns the cached path
    /// (exercises the pre-lock fast path).
    #[tokio::test]
    async fn cache_hit_fast_path() {
        let mut server = mockito::Server::new_async().await;
        let ttf_url = format!("{}/dummy.ttf", server.url());
        setup_mocks_for_download(&mut server, &ttf_url).await;
        let _ttf = server
            .mock("GET", "/dummy.ttf")
            .with_status(200)
            .with_body(b"FAKE_TTF")
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family")
            .with_subset("french") // should be overridden by default_subset "latin"
            .build();
        let first = client.download_font(&query).await.unwrap();
        let query = QueryBuilder::new("Test Family").build();
        // Second call should hit the fast path (file already exists).
        let second = client.download_font(&query).await.unwrap();
        assert_eq!(first, second);
    }

    /// Cached font-list and family-metadata files are reused when not expired.
    #[tokio::test]
    async fn cached_metadata_used_on_second_call() {
        let mut server = mockito::Server::new_async().await;
        let ttf_url = format!("{}/dummy.ttf", server.url());
        // Each mock is set up to only match once.
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .expect(1)
            .create_async()
            .await;
        let _metadata = server
            .mock("GET", mockito::Matcher::Regex(r"v1/fonts".to_string()))
            .with_status(200)
            .with_body(family_metadata_json(&ttf_url))
            .expect(1)
            .create_async()
            .await;
        let _ttf = server
            .mock("GET", "/dummy.ttf")
            .with_status(200)
            .with_body(b"FAKE_TTF")
            .expect(1)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").build();
        client.download_font(&query).await.unwrap();
        // Second call uses cache – mocks would panic if hit again.
        client.download_font(&query).await.unwrap();
    }

    /// Expired metadata is better than none: a cached font needs no network.
    #[tokio::test]
    async fn expired_metadata_serves_when_the_network_fails() {
        let mut server = mockito::Server::new_async().await;
        let _down = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(500)
            .expect_at_least(4)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let family = client.family_cache_dir("test-family");
        let write = |path: PathBuf, json: String| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, json).unwrap();
        };
        write(
            client.font_list_cache_path(),
            format!(r#"{{"expiration":0,"families":{}}}"#, font_list_json()),
        );
        write(
            family.join(FAMILY_CACHE_FILE),
            format!(
                r#"{{"expiration":0,"family":{}}}"#,
                variable_family_metadata_json()
            ),
        );
        write(
            client.variable_cache_path("test-family"),
            format!(
                r#"{{"expiration":0,"variable":{}}}"#,
                include_str!("../tests/assets/variable_metadata.json")
            ),
        );
        write(
            tmp.path().join(AXIS_REGISTRY_CACHE_FILE),
            r#"{"expiration":0,"axes":["wght","slnt"]}"#.to_string(),
        );
        write(
            family.join("latin-standard-normal.woff2"),
            "FAKE".to_string(),
        );
        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_axes(["wght", "slnt"])
            .build();

        let paths = client.download_font(&query).await.unwrap();

        assert_eq!(paths, [family.join("latin-standard-normal.woff2")]);
        _down.assert_async().await;
    }

    /// An expired list that lacks the family says nothing: the network's error does.
    #[tokio::test]
    async fn expired_list_without_the_family() {
        let mut server = mockito::Server::new_async().await;
        let _down = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(500)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        fs::write(
            client.font_list_cache_path(),
            r#"{"expiration":0,"families":{"roboto":"Roboto"}}"#,
        )
        .unwrap();

        let query = QueryBuilder::new("Brand New Font").build();
        let err = client.download_font(&query).await.unwrap_err();

        assert!(
            matches!(err, FontSourceError::MetadataRequestFailed { .. }),
            "expected MetadataRequestFailed, got {err:?}"
        );
    }

    #[tokio::test]
    async fn variable_metadata_is_fetched_and_cached() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .expect(1)
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .expect(1)
            .create_async()
            .await;
        let _variable = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/variable/test-family".to_string()),
            )
            .with_status(200)
            .with_body(include_str!("../tests/assets/variable_metadata.json"))
            .expect(1)
            .create_async()
            .await;
        let _axis_registry = server
            .mock("GET", "/v1/axis-registry")
            .with_status(200)
            .with_body(r#"{"wght":{},"slnt":{}}"#)
            .expect(1)
            .create_async()
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);

        let first = client.variable_metadata("Test Family").await.unwrap();
        let second = client.variable_metadata("Test Family").await.unwrap();

        assert_eq!(first.family, "Inter");
        assert_eq!(first.weight_range(), Some((100.0, 900.0)));
        assert_eq!(second, first);

        let query = QueryBuilder::new("Test Family").with_variable(true).build();
        let cdn_css = client.css(&query).await.unwrap();
        assert!(cdn_css.contains("font-family: 'Test Family';"));
        assert!(cdn_css.contains("fonts/test-family:vf@latest/latin-wght-normal.woff2"));

        let self_hosted_css = client.css_self_hosted(&query, "../", None).await.unwrap();
        assert!(self_hosted_css.contains(
            r#"url("../test-family/latin-wght-normal.woff2") format("woff2-variations")"#
        ));

        let multi_axis_query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_axes(["wght", "slnt"])
            .build();
        let multi_axis_css = client.css(&multi_axis_query).await.unwrap();
        assert!(multi_axis_css.contains("latin-standard-normal.woff2"));
        let multi_axis_self_hosted = client
            .css_self_hosted(&multi_axis_query, "../", None)
            .await
            .unwrap();
        assert!(multi_axis_self_hosted.contains("latin-standard-normal.woff2"));
    }

    #[tokio::test]
    async fn variable_metadata_rejects_non_variable_family() {
        let mut server = mockito::Server::new_async().await;
        setup_mocks_for_download(&mut server, "http://example.com/dummy.ttf").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);

        let err = client.variable_metadata(" Test Family ").await.unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::VariableFontNotSupported { family } if family == "Test Family"
        ));
    }

    #[tokio::test]
    async fn variable_download_rejects_non_variable_family() {
        let mut server = mockito::Server::new_async().await;
        setup_mocks_for_download(&mut server, "http://example.com/dummy.ttf").await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let query = QueryBuilder::new("Test Family").with_variable(true).build();

        let err = client.download_font(&query).await.unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::VariableFontNotSupported { family } if family == "Test Family"
        ));
    }

    #[tokio::test]
    async fn variable_metadata_request_failed() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .create_async()
            .await;
        let _variable = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/variable/test-family".to_string()),
            )
            .with_status(500)
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);

        let err = client.variable_metadata("Test Family").await.unwrap_err();

        assert!(matches!(err, FontSourceError::MetadataRequestFailed { .. }));
    }

    #[tokio::test]
    async fn variable_metadata_parse_failed() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .create_async()
            .await;
        let _variable = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/variable/test-family".to_string()),
            )
            .with_status(200)
            .with_body("not json")
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);

        let err = client.variable_metadata("Test Family").await.unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::ParseResponseFailed {
                task: "getting font variable metadata",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn variable_download_uses_cached_files_and_fallbacks() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let variable_metadata = VariableCacheInfo {
            expiration: u64::MAX,
            variable: FontSourceVariable {
                family: "Test Family".to_string(),
                axes: HashMap::from([(
                    "wght".to_string(),
                    crate::responses::VariableAxis {
                        default: 400.0,
                        min: 100.0,
                        max: 900.0,
                        step: 1.0,
                    },
                )]),
            },
        };
        client
            .write_cache_json_locked(
                &client.variable_cache_path("test-family"),
                &variable_metadata,
            )
            .unwrap();

        let family_cache = client.family_cache_dir("test-family");
        std::fs::create_dir_all(&family_cache).unwrap();
        std::fs::write(
            family_cache.join("latin-full-normal.woff2"),
            b"cached variable font",
        )
        .unwrap();
        std::fs::write(
            family_cache.join("latin-wght-normal.woff2"),
            b"cached variable font",
        )
        .unwrap();

        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_subset("unsupported")
            .with_style("oblique")
            .with_axes(["wght", "full", "standard"])
            .build();
        let paths = client.download_font(&query).await.unwrap();

        assert_eq!(paths, vec![family_cache.join("latin-full-normal.woff2")]);

        let matching_variant = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_subset("cyrillic")
            .with_style("italic")
            .with_axis("wght")
            .build();
        let matching_path = family_cache.join("cyrillic-wght-italic.woff2");
        std::fs::write(&matching_path, b"cached variable font").unwrap();
        let paths = client.download_font(&matching_variant).await.unwrap();
        assert_eq!(paths, vec![matching_path]);
    }

    #[tokio::test]
    async fn variable_download_uses_axis_registry_for_standard_resource() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .expect(1)
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .expect(1)
            .create_async()
            .await;
        let _variable = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/variable/test-family".to_string()),
            )
            .with_status(200)
            .with_body(include_str!("../tests/assets/variable_metadata.json"))
            .expect(1)
            .create_async()
            .await;
        let _axis_registry = server
            .mock("GET", "/v1/axis-registry")
            .with_status(200)
            .with_body(r#"{"wght":{},"slnt":{}}"#)
            .expect(1)
            .create_async()
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let cached_font = client
            .family_cache_dir("test-family")
            .join("cyrillic-standard-italic.woff2");
        std::fs::create_dir_all(cached_font.parent().unwrap()).unwrap();
        std::fs::write(&cached_font, b"cached variable font").unwrap();

        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_subset("cyrillic")
            .with_style("italic")
            .with_axes(["wght", "slnt"])
            .build();
        let paths = client.download_font(&query).await.unwrap();

        assert_eq!(paths, vec![cached_font]);
    }

    #[tokio::test]
    async fn variable_download_rejects_unavailable_axis() {
        let mut server = mockito::Server::new_async().await;
        let _font_list = server
            .mock("GET", mockito::Matcher::Regex(r"fontlist".to_string()))
            .with_status(200)
            .with_body(font_list_json())
            .create_async()
            .await;
        let _family = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"v1/fonts/test-family".to_string()),
            )
            .with_status(200)
            .with_body(variable_family_metadata_json())
            .create_async()
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = client_for(&server, &tmp);
        let variable_metadata = VariableCacheInfo {
            expiration: u64::MAX,
            variable: FontSourceVariable {
                family: "Test Family".to_string(),
                axes: HashMap::new(),
            },
        };
        client
            .write_cache_json_locked(
                &client.variable_cache_path("test-family"),
                &variable_metadata,
            )
            .unwrap();
        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_axis("wdth")
            .build();

        let err = client.download_font(&query).await.unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::AxisNotAvailable { family, axis }
                if family == "Test Family" && axis == "wdth"
        ));
    }

    #[tokio::test]
    async fn variable_download_requires_woff2() {
        let tmp = tempfile::tempdir().unwrap();
        let client = FontSourceClient::with_cache_root(tmp.path()).unwrap();
        let family: FontSourceFamily =
            serde_json::from_str(variable_family_metadata_json()).unwrap();
        let var_meta = FontSourceVariable {
            family: family.family.clone(),
            axes: HashMap::new(),
        };
        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_file_type(FontFileType::Ttf)
            .build();

        let err = client
            .download_variable_font(&family, &var_meta, &query)
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::FontVariantNotAvailable {
                family,
                field: "file_type",
                requested_value
            } if family == "Test Family" && requested_value == "ttf"
        ));
    }

    #[tokio::test]
    async fn variable_download_accepts_mixed_case_metadata_axis() {
        let tmp = tempfile::tempdir().unwrap();
        let client = FontSourceClient::with_cache_root(tmp.path()).unwrap();
        let family: FontSourceFamily =
            serde_json::from_str(variable_family_metadata_json()).unwrap();
        let var_meta = FontSourceVariable {
            family: family.family.clone(),
            axes: HashMap::from([(
                "GRAD".to_string(),
                crate::responses::VariableAxis {
                    default: 0.0,
                    min: -200.0,
                    max: 150.0,
                    step: 1.0,
                },
            )]),
        };
        let query = QueryBuilder::new("Test Family")
            .with_variable(true)
            .with_axis("GRAD")
            .build();
        let cached_path = client
            .family_cache_dir(&family.id)
            .join("latin-grad-normal.woff2");
        std::fs::create_dir_all(cached_path.parent().unwrap()).unwrap();
        std::fs::write(&cached_path, b"cached variable font").unwrap();

        assert_eq!(query.axes().next().map(String::as_str), Some("grad"));
        let paths = client
            .download_variable_font(&family, &var_meta, &query)
            .await
            .unwrap();
        assert_eq!(paths, vec![cached_path]);
    }

    #[tokio::test]
    async fn variable_download_cache_dir_creation_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let client = FontSourceClient::with_cache_root(tmp.path()).unwrap();
        let families_cache = client.families_cache_path();
        std::fs::create_dir_all(&families_cache).unwrap();
        let blocked_id = families_cache.join("blocked-id");
        std::fs::write(&blocked_id, b"not a directory").unwrap();

        let family_json = variable_family_metadata_json().replace("test-family", "blocked-id");
        let family: FontSourceFamily = serde_json::from_str(&family_json).unwrap();
        let variable_metadata = FontSourceVariable {
            family: family.family.clone(),
            axes: HashMap::from([(
                "wght".to_string(),
                crate::responses::VariableAxis {
                    default: 400.0,
                    min: 100.0,
                    max: 900.0,
                    step: 1.0,
                },
            )]),
        };
        let query = QueryBuilder::new("Test Family").with_variable(true).build();

        let err = client
            .download_variable_font(&family, &variable_metadata, &query)
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            FontSourceError::CreateFontCacheDirFailed { .. }
        ));
    }

    /// `collect_concurrent_tasks` maps a Tokio join failure into `ConcurrentTaskFailed`.
    #[tokio::test]
    async fn concurrent_task_failed_error() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            panic!("simulated task panic");
            #[allow(unreachable_code)]
            Ok(())
        });

        let err = FontSourceClient::collect_concurrent_tasks(&mut tasks, "test join set")
            .await
            .unwrap_err();

        assert!(
            matches!(err, FontSourceError::ConcurrentTaskFailed { .. }),
            "expected ConcurrentTaskFailed, got {err:?}"
        );
    }
}
