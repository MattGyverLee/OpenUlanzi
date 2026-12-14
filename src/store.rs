//! Ulanzi Studio plugins from the Ulanzi Community Store, run through the Studio bridge
//! (`studio/bridge.mjs`), which stands in for Ulanzi Studio. Each installs as a plugin folder
//! holding the bridge, the original plugin in `studio/`, and a plugin.toml the bridge writes.
//! A running plugin's files can't be replaced, so installs and removals wait in
//! `plugins/.staged` and happen on the next start, before any plugin runs.
use crate::plugin::{read_manifest, MANIFEST};
use crate::update::{self, agent, USER_AGENT};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Cursor;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The Ulanzi Community Store's catalog. `OPENULANZI_CATALOG` points elsewhere for testing.
const CATALOG: &str = "https://narlei.github.io/ulanzicommunitystore/catalog.json";
const BRIDGE: &str = include_str!("../studio/bridge.mjs");
const STAGED: &str = ".staged";
/// Kept next to plugin.toml, which can't hold anything but the manifest.
const RECEIPT: &str = ".store.json";
/// What a plugin keeps between versions: the bridge saves each button's settings here.
const KEEP: &[&str] = &["settings.json"];
/// Studio plugins keep what they save, such as sign-ins, in their own folder.
const STUDIO: &str = "studio";
/// How long a plugin of the copy that just quit gets to exit and let go of its folder.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// One plugin in the catalog.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Listing {
    /// The OpenUlanzi plugin id: the Studio plugin's own, prefixed.
    pub id: String,
    pub name: String,
    pub description: String,
    pub author: String,
    /// `owner/name` on GitHub.
    pub repo: String,
    pub version: String,
    /// The release to download, and the zip in it.
    pub tag: String,
    pub asset: String,
    /// Whether its author says it works on Windows.
    pub windows: bool,
}

/// A catalog entry as the store's site publishes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    author: String,
    repo: String,
    version: String,
    #[serde(default)]
    platforms: Vec<String>,
    release_tag: String,
    download_url: String,
}

#[derive(Deserialize)]
struct Catalog {
    plugins: Vec<Entry>,
}

/// What is in the plugins folder now, and what changes on the next start.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Local {
    /// Installed plugins by id, with the store version or "" for one added by hand.
    pub installed: BTreeMap<String, String>,
    /// "install" or "remove", by id.
    pub pending: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    repo: String,
    version: String,
}

/// Ids name folders, so they must stay inside the plugins folder.
fn check_id(id: &str) -> Result<()> {
    let fine = !id.is_empty() && id.len() <= 100 && !id.starts_with('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !fine {
        bail!("{id:?} is not a usable plugin id");
    }
    Ok(())
}

fn get_text(url: &str) -> Result<String> {
    let mut response = agent().get(url).header("User-Agent", USER_AGENT).call()?;
    Ok(response.body_mut().read_to_string()?)
}

pub fn catalog() -> Result<Vec<Listing>> {
    catalog_from(&std::env::var("OPENULANZI_CATALOG").unwrap_or_else(|_| CATALOG.to_string()))
}

fn catalog_from(url: &str) -> Result<Vec<Listing>> {
    let catalog: Catalog = serde_json::from_str(&get_text(url).context("reaching the Ulanzi Community Store")?).context("reading the store's catalog")?;
    let mut listings: Vec<Listing> = catalog
        .plugins
        .into_iter()
        .map(|e| Listing {
            id: format!("studio.{}", e.id),
            windows: e.platforms.is_empty() || e.platforms.iter().any(|p| p.starts_with("win")),
            asset: e.download_url.rsplit('/').next().unwrap_or_default().to_string(),
            name: e.name,
            description: e.description,
            author: e.author,
            repo: e.repo,
            version: e.version,
            tag: e.release_tag,
        })
        .filter(|l| check_id(&l.id).is_ok())
        .collect();
    listings.sort_by_key(|l| (!l.windows, l.name.to_lowercase()));
    Ok(listings)
}

/// The id in a plugin.toml, read leniently so a plugin from an older protocol is still found.
fn id_of(folder: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Id {
        id: String,
    }
    let text = fs::read_to_string(folder.join(MANIFEST)).ok()?;
    Some(toml::from_str::<Id>(&text).ok()?.id)
}

fn installed_folder(plugins: &Path, id: &str) -> Option<PathBuf> {
    fs::read_dir(plugins).ok()?.flatten().map(|e| e.path()).find(|p| p.is_dir() && id_of(p).as_deref() == Some(id))
}

pub fn local(dir: &Path) -> Local {
    let plugins = dir.join("plugins");
    let mut local = Local::default();
    for folder in fs::read_dir(&plugins).into_iter().flatten().flatten().map(|e| e.path()) {
        let Some(id) = id_of(&folder) else { continue };
        let receipt: Option<Receipt> = fs::read_to_string(folder.join(RECEIPT)).ok().and_then(|t| serde_json::from_str(&t).ok());
        local.installed.insert(id, receipt.map(|r| r.version).unwrap_or_default());
    }
    for entry in fs::read_dir(plugins.join(STAGED)).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(id) = name.strip_suffix(".remove") {
            local.pending.insert(id.to_string(), "remove".into());
        } else if check_id(&name).is_ok() && !name.ends_with(".tmp") && !name.ends_with(".old") && entry.path().join(MANIFEST).is_file() {
            local.pending.insert(name, "install".into());
        }
    }
    local
}

/// Node.js runs the bridge and the plugins. A copy started from the Start menu may not have the
/// PATH a terminal has, so the usual install places are tried too.
pub fn find_node() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).map(|d| d.join("node.exe")).collect::<Vec<_>>()).unwrap_or_default();
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let usual = [
        Some(PathBuf::from(r"C:\nvm4w\nodejs\node.exe")),
        env("ProgramFiles").map(|d| d.join(r"nodejs\node.exe")),
        env("LOCALAPPDATA").map(|d| d.join(r"Programs\nodejs\node.exe")),
        env("NVM_SYMLINK").map(|d| d.join("node.exe")),
    ];
    on_path.into_iter().chain(usual.into_iter().flatten()).find(|p| p.is_file())
}

fn unpack(zip: &[u8], to: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).context("reading the plugin's zip")?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let path = file.enclosed_name().ok_or_else(|| anyhow!("a file in the zip points outside the plugin"))?;
        let path = to.join(path);
        if file.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        std::io::copy(&mut file, &mut File::create(&path)?).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// A Studio zip holds its plugin folder, with manifest.json, or that folder's files.
fn studio_root(unpacked: &Path) -> Result<PathBuf> {
    if unpacked.join("manifest.json").is_file() {
        return Ok(unpacked.to_path_buf());
    }
    let mut found = fs::read_dir(unpacked)?.flatten().map(|e| e.path()).filter(|p| p.join("manifest.json").is_file());
    match (found.next(), found.next()) {
        (Some(root), None) => Ok(root),
        _ => bail!("the zip has no Ulanzi Studio plugin in it"),
    }
}

/// Turns a Studio plugin's zip into an OpenUlanzi plugin folder at `folder`.
fn prepare(zip: &[u8], folder: &Path, id: &str, node: &Path) -> Result<()> {
    let unpacked = folder.with_extension("zip");
    let _ = fs::remove_dir_all(&unpacked);
    let result = (|| {
        unpack(zip, &unpacked)?;
        fs::create_dir_all(folder)?;
        fs::rename(studio_root(&unpacked)?, folder.join("studio")).context("unpacking the plugin")?;
        fs::write(folder.join("bridge.mjs"), BRIDGE)?;
        let adapted = Command::new(node)
            .args(["bridge.mjs", "adapt", ".", id])
            .current_dir(folder)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("running Node.js")?;
        if !adapted.status.success() {
            bail!("{}", String::from_utf8_lossy(&adapted.stderr).trim());
        }
        let manifest = read_manifest(&folder.join(MANIFEST))?;
        if manifest.id != id {
            bail!("the bridge made {}, not {id}", manifest.id);
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&unpacked);
    result
}

/// Puts a prepared plugin folder in `.staged/<id>`, ready for the next start.
fn stage(plugins: &Path, listing: &Listing, prepared: &Path) -> Result<()> {
    let staged = plugins.join(STAGED);
    let target = staged.join(&listing.id);
    let receipt = Receipt { repo: listing.repo.clone(), version: listing.version.clone() };
    fs::write(prepared.join(RECEIPT), serde_json::to_string(&receipt)?)?;
    let _ = fs::remove_dir_all(&target);
    let _ = fs::remove_file(staged.join(format!("{}.remove", listing.id)));
    fs::rename(prepared, &target).context("staging the plugin")
}

/// The release's zip, checked against GitHub's checksum when the release has one.
fn download(listing: &Listing) -> Result<Vec<u8>> {
    let api = format!("https://api.github.com/repos/{}/releases/tags/{}", listing.repo, listing.tag);
    let release: serde_json::Value = serde_json::from_str(&get_text(&api).context("reaching GitHub")?)?;
    let asset = release["assets"]
        .as_array()
        .and_then(|assets| assets.iter().find(|a| a["name"] == listing.asset.as_str()))
        .ok_or_else(|| anyhow!("release {} has no {}", listing.tag, listing.asset))?;
    let url = asset["browser_download_url"].as_str().ok_or_else(|| anyhow!("{} has no download", listing.asset))?;
    let zip = update::get(url)?;
    // Files uploaded before GitHub kept checksums have none, so those go on HTTPS alone.
    if let Some(sha256) = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")) {
        update::verified(&zip, sha256)?;
    }
    Ok(zip)
}

/// Downloads and adapts a plugin, which replaces any installed copy on the next start.
pub fn install(dir: &Path, listing: &Listing) -> Result<()> {
    check_id(&listing.id)?;
    let node = find_node().ok_or_else(|| anyhow!("Ulanzi Studio plugins need Node.js. Install it from nodejs.org, then try again."))?;
    let zip = download(listing)?;
    let plugins = dir.join("plugins");
    let prepared = plugins.join(STAGED).join(format!("{}.tmp", listing.id));
    let _ = fs::remove_dir_all(&prepared);
    let result = prepare(&zip, &prepared, &listing.id, &node).and_then(|()| stage(&plugins, listing, &prepared));
    let _ = fs::remove_dir_all(&prepared);
    result
}

/// Cancels a staged install, or removes the plugin on the next start.
pub fn remove(dir: &Path, id: &str) -> Result<()> {
    check_id(id)?;
    let (plugins, staged) = (dir.join("plugins"), dir.join("plugins").join(STAGED));
    if staged.join(id).is_dir() {
        // Cancelling an update keeps the installed copy.
        return Ok(fs::remove_dir_all(staged.join(id))?);
    }
    if installed_folder(&plugins, id).is_some() {
        fs::create_dir_all(&staged)?;
        fs::write(staged.join(format!("{id}.remove")), "")?;
    }
    Ok(())
}

/// Moves a folder out of the way first: Windows refuses the move while a file in it is open or
/// a process runs in it, so a plugin still running is never left half deleted. After a restart
/// the old copy's plugins only learn it has gone when their stdin closes, so this waits for them.
fn retire(folder: &Path, staged: &Path, id: &str) -> Result<()> {
    let old = staged.join(format!("{id}.old"));
    let _ = fs::remove_dir_all(&old);
    let deadline = std::time::Instant::now() + RELEASE_WAIT;
    while let Err(e) = fs::rename(folder, &old) {
        if std::time::Instant::now() >= deadline {
            return Err(e).with_context(|| format!("{} is in use", folder.display()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

/// Copies what is in `from` but not in `to`: files a plugin wrote for itself, which no release has.
fn keep_missing(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)?.flatten() {
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        if source.is_dir() {
            fs::create_dir_all(&target)?;
            keep_missing(&source, &target)?;
        } else if !target.exists() {
            fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

fn apply(plugins: &Path, staged: &Path, name: &str) -> Result<()> {
    if let Some(id) = name.strip_suffix(".remove") {
        if let Some(folder) = installed_folder(plugins, id) {
            retire(&folder, staged, id)?;
        }
        return Ok(fs::remove_file(staged.join(name))?);
    }
    if let Some(folder) = installed_folder(plugins, name) {
        for file in KEEP {
            if folder.join(file).is_file() && !staged.join(name).join(file).exists() {
                fs::copy(folder.join(file), staged.join(name).join(file))?;
            }
        }
        if folder.join(STUDIO).is_dir() && staged.join(name).join(STUDIO).is_dir() {
            keep_missing(&folder.join(STUDIO), &staged.join(name).join(STUDIO))?;
        }
        retire(&folder, staged, name)?;
    }
    let target = plugins.join(name);
    if target.exists() {
        bail!("{} already holds another plugin", target.display());
    }
    Ok(fs::rename(staged.join(name), target)?)
}

/// Carries out staged installs and removals. Called before any plugin is read or started.
/// One that fails stays staged and is tried again next time.
pub fn apply_staged(plugins: &Path) {
    let staged = plugins.join(STAGED);
    let Ok(entries) = fs::read_dir(&staged) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if name.ends_with(".tmp") || name.ends_with(".old") || name.ends_with(".zip") {
            let _ = fs::remove_dir_all(&path); // left by an install or update that was cut short
            continue;
        }
        let id = name.strip_suffix(".remove").unwrap_or(&name);
        if check_id(id).is_err() || !(name.ends_with(".remove") || path.join(MANIFEST).is_file()) {
            continue;
        }
        if let Err(e) = apply(plugins, &staged, &name) {
            eprintln!("plugin store: {name} waits for the next start: {e:#}");
        }
    }
    let _ = fs::remove_dir(&staged); // only goes once it is empty
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use zip::write::SimpleFileOptions;

    /// Answers each request with the body for its path, until the test ends.
    fn serve(routes: Vec<(String, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0; 2048];
                let n = stream.read(&mut request).unwrap_or(0);
                let path = String::from_utf8_lossy(&request[..n]).split(' ').nth(1).unwrap_or_default().to_string();
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b.clone());
                let (status, body) = body.map_or(("404 Not Found", vec![]), |b| ("200 OK", b));
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&body));
            }
        });
        base
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openulanzi-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("plugins")).unwrap();
        dir
    }

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn listing(id: &str, version: &str) -> Listing {
        Listing {
            id: id.into(),
            name: "Test".into(),
            description: String::new(),
            author: String::new(),
            repo: "someone/test".into(),
            version: version.into(),
            tag: format!("v{version}"),
            asset: "test.zip".into(),
            windows: true,
        }
    }

    /// A prepared plugin folder, as `prepare` leaves one, with one file to tell versions apart.
    fn prepared(plugins: &Path, id: &str, marker: &str) -> PathBuf {
        let folder = plugins.join(STAGED).join(format!("{id}.tmp"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(MANIFEST), format!("protocol = 1\nid = '{id}'\nname = 'Test'\ncommand = ['x.exe']\n")).unwrap();
        fs::write(folder.join("marker.txt"), marker).unwrap();
        folder
    }

    const STUDIO_MANIFEST: &str = r#"{
        "UUID": "com.someone.clock.plugin", "Name": "Clock", "Author": "Someone", "CodePath": "plugin/app.js",
        "Actions": [
            { "Name": "Time", "UUID": "com.someone.clock.plugin.time", "PropertyInspectorPath": "pi/time.html", "States": [{ "Image": "time.png" }] },
            { "Name": "Spin", "UUID": "com.someone.clock.plugin.spin", "Controllers": ["Encoder"] }
        ]
    }"#;

    #[test]
    fn a_studio_plugin_is_adapted_to_run_through_the_bridge() {
        let dir = folder("adapt");
        let node = find_node().expect("these tests need Node.js");
        let zip = zip_of(&[("com.someone.clock.ulanziPlugin/manifest.json", STUDIO_MANIFEST), ("com.someone.clock.ulanziPlugin/plugin/app.js", "")]);
        let target = dir.join("clock");
        prepare(&zip, &target, "studio.clock", &node).unwrap();
        assert_eq!(read_manifest(&target.join(MANIFEST)).unwrap().id, "studio.clock");
        let toml = fs::read_to_string(target.join(MANIFEST)).unwrap();
        assert!(toml.contains("id = \"time\"") && toml.contains("settings = true"), "{toml}");
        assert!(!toml.contains("spin"), "knob-only actions are left out: {toml}");
        assert!(target.join("studio/plugin/app.js").is_file() && target.join("bridge.mjs").is_file());

        let web_page = STUDIO_MANIFEST.replace("plugin/app.js", "plugin/app.html");
        let err = prepare(&zip_of(&[("manifest.json", &web_page)]), &dir.join("web"), "studio.web", &node).unwrap_err();
        assert!(err.to_string().contains("web page"), "{err:#}");
        assert!(prepare(&zip_of(&[("readme.md", "")]), &dir.join("none"), "studio.none", &node).is_err());
        let escape = zip_of(&[("manifest.json", STUDIO_MANIFEST), ("../evil.txt", "")]);
        assert!(prepare(&escape, &dir.join("evil"), "studio.evil", &node).is_err());
        assert!(!dir.join("evil.txt").exists());
    }

    #[test]
    fn an_install_waits_for_the_next_start() {
        let dir = folder("install");
        let plugins = dir.join("plugins");
        stage(&plugins, &listing("a.test", "1.0.0"), &prepared(&plugins, "a.test", "1")).unwrap();
        assert_eq!(local(&dir).pending["a.test"], "install");
        assert!(local(&dir).installed.is_empty());
        apply_staged(&plugins);
        assert_eq!(fs::read_to_string(plugins.join("a.test/marker.txt")).unwrap(), "1");
        assert_eq!(local(&dir), Local { installed: [("a.test".into(), "1.0.0".into())].into(), pending: BTreeMap::new() });
        assert!(!plugins.join(STAGED).exists());
    }

    #[test]
    fn an_update_replaces_a_folder_whatever_it_is_called_and_keeps_settings() {
        let dir = folder("update");
        let plugins = dir.join("plugins");
        fs::create_dir_all(plugins.join("by-hand")).unwrap();
        fs::write(plugins.join("by-hand/plugin.toml"), "protocol = 1\nid = 'a.test'\nname = 'T'\ncommand = ['x']\n").unwrap();
        fs::write(plugins.join("by-hand/settings.json"), "{\"time|\":{}}").unwrap();
        fs::create_dir_all(plugins.join("by-hand/studio/.data")).unwrap();
        fs::write(plugins.join("by-hand/studio/.data/accounts.json"), "signed in").unwrap();
        fs::write(plugins.join("by-hand/studio/app.js"), "old").unwrap();
        assert_eq!(local(&dir).installed["a.test"], "", "added by hand, so no version");
        let new = prepared(&plugins, "a.test", "2");
        fs::create_dir_all(new.join("studio")).unwrap();
        fs::write(new.join("studio/app.js"), "new").unwrap();
        stage(&plugins, &listing("a.test", "2.0.0"), &new).unwrap();
        apply_staged(&plugins);
        assert!(!plugins.join("by-hand").exists());
        assert_eq!(fs::read_to_string(plugins.join("a.test/studio/app.js")).unwrap(), "new", "the release's files win");
        assert_eq!(fs::read_to_string(plugins.join("a.test/studio/.data/accounts.json")).unwrap(), "signed in");
        assert_eq!(fs::read_to_string(plugins.join("a.test/marker.txt")).unwrap(), "2");
        assert_eq!(fs::read_to_string(plugins.join("a.test/settings.json")).unwrap(), "{\"time|\":{}}");
        assert_eq!(local(&dir).installed["a.test"], "2.0.0");
    }

    #[test]
    fn an_update_waits_for_the_old_plugin_to_let_go_of_its_folder() {
        let dir = folder("busy");
        let plugins = dir.join("plugins");
        stage(&plugins, &listing("a.test", "1.0.0"), &prepared(&plugins, "a.test", "1")).unwrap();
        apply_staged(&plugins);
        stage(&plugins, &listing("a.test", "2.0.0"), &prepared(&plugins, "a.test", "2")).unwrap();
        // Like a plugin of the copy that just quit, still running in its folder for a moment.
        let mut old = Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Milliseconds 800"])
            .current_dir(plugins.join("a.test"))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        apply_staged(&plugins);
        old.wait().unwrap();
        assert_eq!(local(&dir), Local { installed: [("a.test".into(), "2.0.0".into())].into(), pending: BTreeMap::new() });
    }

    #[test]
    fn a_removal_waits_and_an_install_can_be_cancelled() {
        let dir = folder("remove");
        let plugins = dir.join("plugins");
        stage(&plugins, &listing("a.test", "1.0.0"), &prepared(&plugins, "a.test", "1")).unwrap();
        remove(&dir, "a.test").unwrap();
        assert_eq!(local(&dir), Local::default(), "cancelled before it was ever installed");
        stage(&plugins, &listing("a.test", "1.0.0"), &prepared(&plugins, "a.test", "1")).unwrap();
        apply_staged(&plugins);
        stage(&plugins, &listing("a.test", "2.0.0"), &prepared(&plugins, "a.test", "2")).unwrap();
        remove(&dir, "a.test").unwrap();
        assert_eq!(local(&dir).installed["a.test"], "1.0.0", "cancelling an update keeps what is installed");
        assert!(local(&dir).pending.is_empty());
        remove(&dir, "a.test").unwrap();
        assert_eq!(local(&dir).pending["a.test"], "remove");
        assert!(plugins.join("a.test").exists());
        apply_staged(&plugins);
        assert_eq!(local(&dir), Local::default());
        assert!(remove(&dir, "../a").is_err());
    }

    #[test]
    fn the_catalog_lists_store_plugins_under_their_own_ids() {
        let entry = |id: &str, platforms: &str| {
            format!(r#"{{"id":"{id}","name":"{id}","repo":"someone/x","version":"1.0.0","platforms":{platforms},"releaseTag":"v1.0.0","downloadUrl":"https://github.com/someone/x/releases/latest/download/{id}.zip","stars":3}}"#)
        };
        let catalog = format!(
            r#"{{"count":4,"plugins":[{},{},{},{}]}}"#,
            entry("mac.only", r#"["mac"]"#),
            entry("both", r#"["mac","windows"]"#),
            entry("../bad", "[]"),
            entry("Any", "[]")
        );
        let base = serve(vec![("/catalog.json".into(), catalog.into_bytes())]);
        let listings = catalog_from(&format!("{base}/catalog.json")).unwrap();
        let shown: Vec<_> = listings.iter().map(|l| (l.id.as_str(), l.windows)).collect();
        assert_eq!(shown, [("studio.Any", true), ("studio.both", true), ("studio.mac.only", false)], "Windows ones first");
        assert_eq!((listings[1].tag.as_str(), listings[1].asset.as_str()), ("v1.0.0", "both.zip"));
    }

    /// Installs a real plugin from the live store and waits for it to draw `drawn` through the
    /// bridge. Needs the network, so these only run when asked: cargo test -- --ignored
    fn live_install(repo: &str, drawn: &str) {
        use crate::config::PluginView;
        use crate::plugin::Plugins;
        use std::collections::HashSet;
        let dir = folder(&repo.replace('/', "-"));
        let listing = catalog().unwrap().into_iter().find(|l| l.repo == repo).expect("in the store");
        install(&dir, &listing).unwrap();
        assert_eq!(local(&dir).pending[&listing.id], "install");
        let plugins = Plugins::load(&dir); // applies the staged install
        assert_eq!(local(&dir).installed[&listing.id], listing.version);
        plugins.start();
        let button = plugins.state()[0].buttons[0].clone();
        assert!(button.settings, "it has a settings page");
        let view = PluginView { id: listing.id.clone(), view: button.id, params: BTreeMap::new() };
        let instance = view.instance();
        plugins.show("deck", HashSet::from([view]));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut seen = 0;
        loop {
            let svg = plugins.surfaces(&mut seen).and_then(|s| s.get(&instance)?.get(&0).map(|b| b.svg.clone()));
            if svg.is_some_and(|svg| svg.contains(drawn)) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{drawn} never drawn: {:?}", plugins.state()[0].error);
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[test]
    #[ignore]
    fn the_live_countdown_plugin_installs_and_draws() {
        live_install("arkamax404-max/SimpleCountDownPlugIn", "05:00");
    }

    #[test]
    #[ignore]
    fn the_live_claude_usage_plugin_installs_and_draws() {
        live_install("narlei/ulanzideck_claude", "<svg"); // its loading face, so no account is needed
    }
}
