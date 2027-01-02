use fontsource_downloader::{FontFileType, FontQuery, FontSourceClient, QueryBuilder, Weight};

async fn test_download(query: &FontQuery) {
    let _ = env_logger::builder().is_test(true).try_init();
    let tmp_cache_dir = tempfile::tempdir().unwrap();
    let client = FontSourceClient::with_cache_root(tmp_cache_dir.path()).unwrap();
    let mut font_paths = client.download_font(query).await.unwrap();
    assert!(!font_paths.is_empty());
    for p in &font_paths {
        assert!(p.exists());
        println!("Downloaded font to: {}", p.to_string_lossy());
    }
    // fetch it again to verify cache hit
    let mut cached_font_paths = client.download_font(query).await.unwrap();
    // They come in the order in which they are ready.
    font_paths.sort();
    cached_font_paths.sort();
    assert_eq!(font_paths, cached_font_paths);
}

#[tokio::test]
async fn download_roboto_regular() {
    let query = QueryBuilder::new("Roboto").build();
    test_download(&query).await;
}

/// Lato's `ttf` files are on no server: they are made from the `woff2` files.
#[tokio::test]
async fn download_lato_ttf() {
    let query = QueryBuilder::new("Lato")
        .with_weight(Weight::Bold)
        .with_style("italic")
        .with_file_type(FontFileType::Ttf)
        .with_file_type(FontFileType::Woff2)
        .build();
    test_download(&query).await;
}

#[tokio::test]
async fn download_roboto_variable() {
    let query = QueryBuilder::new("Roboto").with_variable(true).build();
    test_download(&query).await;
}

/// Every URL of a whole font is one of its files, and the other way around.
async fn check_whole_font(client: FontSourceClient, family: &str, version: &str, rules: usize) {
    let dir = client.whole_font(family, version).await.unwrap();
    check_directory(&dir, family, rules);
}

fn check_directory(dir: &std::path::Path, family: &str, rules: usize) {
    let id = fontsource_downloader::family_id(family);
    let css = std::fs::read_to_string(dir.join(format!("{id}.css"))).unwrap();
    assert_eq!(css.matches("@font-face").count(), rules, "{family}");
    assert!(dir.join("LICENSE").is_file());
    let mut named: Vec<_> = css
        .split("url(./files/")
        .skip(1)
        .map(|rest| rest.split(')').next().unwrap().to_string())
        .collect();
    named.sort();
    let mut files: Vec<_> = std::fs::read_dir(dir.join("files"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(named, files, "{family}");
}

#[tokio::test]
async fn whole_fonts() {
    let cache = tempfile::tempdir().unwrap();
    let client = FontSourceClient::with_cache_root(cache.path()).unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for (family, version, rules) in [
        // A variable font with italics, and one without, of an axis that is not the weight.
        ("Roboto Mono", "6.0.1", 14),
        ("Climate Crisis", "6.0.2", 5),
        // Static fonts: an ordinary one, one that is bold only, one without a regular weight.
        ("Lato", "6.0.3", 32),
        ("UnifrakturCook", "6.0.0", 2),
        ("Open Sans Condensed", "6.0.1", 24),
        // With `woff` files in its stylesheets.
        ("Lato", "5.2.5", 8),
    ] {
        tasks.spawn(check_whole_font(client.clone(), family, version, rules));
    }
    while let Some(checked) = tasks.join_next().await {
        checked.unwrap();
    }
}

/// The static font of a family that has a variable one: each file is a font once converted.
#[tokio::test]
async fn whole_static_font() {
    let cache = tempfile::tempdir().unwrap();
    let client = FontSourceClient::with_cache_root(cache.path()).unwrap();
    let dir = client
        .whole_static_font("Roboto Mono", "6.0.1")
        .await
        .unwrap();
    // Seven alphabets, in two weights, upright and italic.
    check_directory(&dir, "Roboto Mono", 28);
    for file in std::fs::read_dir(dir.join("files")).unwrap() {
        let woff2 = std::fs::read(file.unwrap().path()).unwrap();
        let ttf = fontsource_downloader::woff2_to_ttf(&woff2).unwrap();
        assert!(ttf.starts_with(&[0, 1, 0, 0]));
    }
}

#[tokio::test]
async fn newest_version() {
    let client = FontSourceClient::new().unwrap();
    let newest = client.newest_version("Roboto").await.unwrap();
    assert!(newest.starts_with(|c: char| c.is_ascii_digit()), "{newest}");
}
