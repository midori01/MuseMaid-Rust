//! `-x`: puts an avatar into a template picture and sends it as a sticker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use grammers_client::message::InputMessage;
use grammers_client::peer::Peer;
use grammers_session::types::PeerId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::account::find_user;
use crate::context::Ctx;
use crate::markdown::escape;
use crate::util::{curl, env_nonempty, home_path, output, unique_id, write_private, TempPath};

const SOURCE: &str = "https://repo.lvlv.lv/eat";
const COMPOSE: &str = include_str!("eatx.py");

/// Kept in `eat-kv.json`.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    /// Empty: unsubscribed. Missing: the default source.
    #[serde(rename = "eat.configFileRemoteUrl", skip_serializing_if = "Option::is_none")]
    config_url: Option<String>,
    /// Template id, with a leading `.` to rotate the avatar.
    #[serde(rename = "eat.default-config", skip_serializing_if = "Option::is_none")]
    default_template: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Template {
    x: i64,
    y: i64,
    /// Template that then adds our own avatar.
    next: Option<String>,
    /// Draw the avatar behind the picture.
    swap: bool,
}

struct Catalogue {
    templates: Vec<(String, Template)>,
    verbs: HashMap<String, String>,
    /// URLs of all template files.
    files: Vec<String>,
}

impl Catalogue {
    fn builtin() -> Self {
        let positions = [(297, 288), (85, 368), (127, 105), (76, 325), (256, 160), (298, 22)];
        let template = |(i, (x, y))| (format!("{}", i + 1), Template { x, y, next: None, swap: false });
        Self {
            templates: positions.into_iter().enumerate().map(template).collect(),
            verbs: HashMap::from([("6".into(), "kick".into())]),
            files: (1..=6).flat_map(|i| [format!("{SOURCE}/eat{i}.png"), format!("{SOURCE}/mask{i}.png")]).collect(),
        }
    }

    /// The built-in templates plus those of a config file.
    fn parse(text: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct File {
            positions: Map<String, Value>,
            notifies: HashMap<String, String>,
            #[serde(default)]
            extension_config: Map<String, Value>,
            need_download_file_list: Vec<String>,
        }
        let file: File = serde_json::from_str(text)?;
        let mut catalogue = Self::builtin();
        for (id, position) in file.positions {
            let number = |i: usize| {
                let number = position.get(i).and_then(Value::as_f64);
                number.map(|n| n as i64).with_context(|| format!("bad position of template {id}"))
            };
            let template = Template {
                x: number(0)?,
                y: number(1)?,
                next: position.get(2).and_then(Value::as_str).map(str::to_string),
                swap: file.extension_config.get(&id).is_some_and(|config| config["isSwap"] == true),
            };
            match catalogue.templates.iter_mut().find(|(known, _)| *known == id) {
                Some((_, known)) => *known = template,
                None => catalogue.templates.push((id, template)),
            }
        }
        catalogue.verbs.extend(file.notifies);
        let builtin = std::mem::replace(&mut catalogue.files, file.need_download_file_list);
        for url in builtin {
            if catalogue.url(file_name(&url)).is_none() {
                catalogue.files.push(url);
            }
        }
        Ok(catalogue)
    }

    fn get(&self, id: &str) -> Option<&Template> {
        self.templates.iter().find(|(known, _)| known == id).map(|(_, template)| template)
    }

    /// Ids to choose from; second layers are not templates of their own.
    fn ids(&self) -> Vec<&str> {
        let is_layer = |id: &str| self.templates.iter().any(|(_, template)| template.next.as_deref() == Some(id));
        self.templates.iter().map(|(id, _)| id.as_str()).filter(|id| !is_layer(id)).collect()
    }

    fn url(&self, name: &str) -> Option<String> {
        self.files.iter().find(|url| file_name(url) == name).cloned()
    }
}

fn file_name(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or_default()
}

struct Store {
    dir: PathBuf,
    settings: Settings,
}

impl Store {
    fn open() -> Self {
        let dir = env_nonempty("MUSEMAID_EAT_DIR").map_or_else(|| home_path("musemaid/plugins/eat"), PathBuf::from);
        let settings = std::fs::read(dir.join("eat-kv.json")).ok().and_then(|text| serde_json::from_slice(&text).ok());
        Self { dir, settings: settings.unwrap_or_default() }
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        Ok(write_private(&self.dir.join("eat-kv.json"), &serde_json::to_vec(&self.settings)?)?)
    }

    fn config_url(&self) -> Option<String> {
        let url = self.settings.config_url.clone().unwrap_or_else(|| format!("{SOURCE}/config.json"));
        Some(url).filter(|url| !url.is_empty())
    }

    async fn catalogue(&self) -> Result<Catalogue> {
        let path = self.dir.join("config.json");
        if !path.exists() {
            let Some(url) = self.config_url() else { return Ok(Catalogue::builtin()) };
            if let Err(e) = self.fetch_config(&url).await {
                eprintln!("musemaid: x: using the built-in templates: {e:#}");
                return Ok(Catalogue::builtin());
            }
        }
        Catalogue::parse(&std::fs::read_to_string(path)?).context("bad config file")
    }

    async fn fetch_config(&self, url: &str) -> Result<Catalogue> {
        let text = String::from_utf8(output(curl().args(["-f", "-m", "60", "--proto", "=http,https", "--", url])).await?)?;
        let catalogue = Catalogue::parse(&text).context("bad config file")?;
        std::fs::create_dir_all(&self.dir)?;
        write_private(&self.dir.join("config.json"), text.as_bytes())?;
        Ok(catalogue)
    }

    /// Download files over one connection; all or none are replaced.
    async fn download(&self, urls: &[String]) -> Result<()> {
        if urls.is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let staging = TempPath::within(&self.dir);
        std::fs::create_dir(&*staging)?;
        let mut command = curl();
        command.args(["-f", "--fail-early", "-m", "60", "--proto", "=http,https"]);
        let mut names = Vec::new();
        for url in urls {
            let name = file_name(url);
            ensure!(name.ends_with(".png"), "{url} is not a PNG");
            command.arg("-o").arg(staging.join(name)).arg("--url").arg(url);
            names.push(name);
        }
        output(&mut command).await?;
        for name in names {
            std::fs::rename(staging.join(name), self.dir.join(name))?;
        }
        Ok(())
    }
}

pub async fn run(ctx: &Ctx) -> Result<()> {
    let words = ctx.words();
    let mut store = Store::open();
    if let [word] = words[..] {
        if word.starts_with(['-', '/', '!', '！']) {
            let text = manage(&mut store, word).await?;
            return ctx.edit(&text).await;
        }
    }
    let catalogue = store.catalogue().await?;
    let is_spec = |word: &str| word.starts_with('.') || catalogue.get(word).is_some();
    let (user, spec) = match words[..] {
        [] => (None, None),
        [spec] if ctx.reply.is_some() || is_spec(spec) => (None, Some(spec)),
        [user] => (Some(user), None),
        [user, spec] => (Some(user), Some(spec)),
        _ => return ctx.edit("Oops ~ invalid parameters.").await,
    };
    let (id, rotate) = choose(&catalogue, spec, store.settings.default_template.as_deref());
    let template = catalogue.get(&id).with_context(|| format!("there is no template {id}"))?;
    let verb = catalogue.verbs.get(&id).map_or("eat avatar", String::as_str);
    ctx.edit(&format!("Generating {} image . . .", escape(verb))).await?;

    let target = match (user, &ctx.reply) {
        (Some(user), _) => find_user(ctx, user).await,
        (None, Some(reply)) => reply.sender_ref().await.ok().flatten(),
        (None, None) => Some(ctx.msg.sender_ref().await.ok().flatten().unwrap_or(PeerId::self_user().to_ambient_ref())),
    };
    let target = match target {
        Some(peer) => Some(ctx.client().resolve_peer(peer).await?),
        None => None,
    };
    let Some(avatar) = avatar(ctx, target.as_ref()).await else {
        return ctx.edit("This user has not set an avatar, or their avatar is not visible to you.").await;
    };
    let mut layers = vec![(id.as_str(), template, &avatar, rotate)];
    let own_avatar;
    if let Some((next, template)) = template.next.as_deref().and_then(|next| Some((next, catalogue.get(next)?))) {
        own_avatar = self::avatar(ctx, Some(&Peer::User(ctx.client().get_me().await?))).await;
        layers.extend(own_avatar.as_ref().map(|avatar| (next, template, avatar, false)));
    }

    let mut files = vec![format!("eat{id}.png")];
    files.extend(layers.iter().map(|(id, ..)| format!("mask{id}.png")));
    files.retain(|name| !store.dir.join(name).exists());
    let urls: Option<Vec<String>> = files.iter().map(|name| catalogue.url(name)).collect();
    store.download(&urls.context("the config lists no files for this template")?).await.context("cannot download the template")?;

    let sticker = compose(&store.dir, &layers).await?;
    let file = ctx.app.upload("sticker.webp", &sticker).await?;
    ctx.send_reply(InputMessage::new().document(file)).await?;
    ctx.delete_answer().await
}

async fn compose(dir: &Path, layers: &[(&str, &Template, &TempPath, bool)]) -> Result<Vec<u8>> {
    let sticker = TempPath::new(".webp");
    let layers: Vec<Value> = layers
        .iter()
        .map(|(id, template, avatar, rotate)| {
            json!({
                "template": id,
                "position": [template.x, template.y],
                "swap": template.swap,
                "avatar": avatar.to_string_lossy(),
                "rotate": rotate,
            })
        })
        .collect();
    let job = json!({"dir": dir.to_string_lossy(), "layers": layers, "out": sticker.to_string_lossy()});
    crate::util::run(60, "python3", &["-c", COMPOSE, &job.to_string()]).await?;
    Ok(std::fs::read(&*sticker)?)
}

/// Template and whether to rotate the avatar: from the argument, else the
/// default, else random.
fn choose(catalogue: &Catalogue, spec: Option<&str>, default: Option<&str>) -> (String, bool) {
    let mut rotate = false;
    for spec in [spec, default].into_iter().flatten() {
        let id = spec.strip_prefix('.');
        rotate |= id.is_some();
        let id = id.unwrap_or(spec);
        if !id.is_empty() {
            return (id.into(), rotate);
        }
    }
    let ids = catalogue.ids();
    let id = ids.get((unique_id() % 6) as usize).or(ids.first()).copied();
    (id.unwrap_or("1").into(), rotate)
}

async fn manage(store: &mut Store, word: &str) -> Result<String> {
    if let Some(id) = word.strip_prefix('-') {
        store.settings.default_template = Some(id.to_string()).filter(|id| !id.is_empty());
        if let Some(id) = &store.settings.default_template {
            let known = store.catalogue().await?.get(id.trim_start_matches('.')).is_some();
            ensure!(known || id == ".", "there is no template {id}");
        }
        store.save()?;
        return Ok(match &store.settings.default_template {
            Some(id) => format!("Default config set to: {}", escape(id)),
            None => "Cleared the default config".into(),
        });
    }
    let Some(request) = word.strip_prefix('/') else {
        let ids = store.catalogue().await?.ids().join(", ");
        return Ok(format!("Available templates:\n{}", escape(&ids)));
    };
    if request == "delete" {
        store.settings.config_url = Some(String::new());
        store.save()?;
        let _ = std::fs::remove_file(store.dir.join("config.json"));
        return Ok("Cleared the remote config file url".into());
    }
    if request.starts_with("http") {
        let catalogue = store.fetch_config(request).await?;
        store.settings.config_url = Some(request.into());
        store.save()?;
        store.download(&catalogue.files).await?;
        return Ok("Downloaded and loaded the config file successfully".into());
    }
    let Some(url) = store.config_url() else {
        return Ok("You have not subscribed to a remote config file, so there's nothing to update 🔨".into());
    };
    let catalogue = store.fetch_config(&url).await?;
    if request.is_empty() {
        store.download(&catalogue.files).await?;
        return Ok("Updated the config file from remote successfully".into());
    }
    let ids: Vec<&str> = request.split([',', '，']).filter(|id| !id.is_empty()).collect();
    let files = ids.iter().flat_map(|id| [format!("eat{id}.png"), format!("mask{id}.png")]);
    let urls: Vec<String> = files.filter_map(|name| catalogue.url(&name)).collect();
    ensure!(!urls.is_empty(), "the config lists no such template");
    store.download(&urls).await?;
    Ok(format!("Updated templates: {}", escape(&ids.join(", "))))
}

async fn avatar(ctx: &Ctx, peer: Option<&Peer>) -> Option<TempPath> {
    let (client, peer) = (ctx.client(), peer?);
    let path = TempPath::new(".jpg");
    // The current photo first: the photo list can be private.
    if let Ok(Some(photo)) = peer.photo(true).await {
        match client.download_media(&photo, &*path).await {
            Ok(()) => return Some(path),
            Err(e) => eprintln!("musemaid: x: avatar: {e}"),
        }
    }
    let photo = client.iter_profile_photos(peer.to_ref().await.ok()??).next().await.ok()??;
    match client.download_media(&photo, &*path).await {
        Ok(()) => Some(path),
        Err(e) => {
            eprintln!("musemaid: x: profile photo: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"{
        "positions": {"1": [1.0, 2], "cat": [3, 4, "cat2"], "cat2": [5, 6], "cat20": [7, 8]},
        "notifies": {"cat": "pet"},
        "extensionConfig": {"cat": {"isSwap": true}},
        "needDownloadFileList": ["https://example.com/a/eatcat.png"]
    }"#;

    #[test]
    fn config() {
        let catalogue = Catalogue::parse(CONFIG).unwrap();
        assert_eq!(catalogue.get("cat"), Some(&Template { x: 3, y: 4, next: Some("cat2".into()), swap: true }));
        assert_eq!(catalogue.get("1").unwrap().x, 1);
        assert_eq!(catalogue.ids(), ["1", "2", "3", "4", "5", "6", "cat", "cat20"]);
        assert_eq!(catalogue.url("eatcat.png").unwrap(), "https://example.com/a/eatcat.png");
        assert_eq!(catalogue.url("eat1.png").unwrap(), "https://repo.lvlv.lv/eat/eat1.png");
        assert_eq!(catalogue.url("maskcat.png"), None);
        assert!(Catalogue::parse(r#"{"positions": {"1": ["x"]}, "notifies": {}, "needDownloadFileList": []}"#).is_err());
    }

    #[test]
    fn choosing() {
        let catalogue = Catalogue::builtin();
        let choose = |spec, default| super::choose(&catalogue, spec, default);
        assert_eq!(choose(Some("3"), Some(".5")), ("3".into(), false));
        assert_eq!(choose(Some(".3"), None), ("3".into(), true));
        assert_eq!(choose(Some("."), Some("5")), ("5".into(), true));
        assert_eq!(choose(None, Some(".5")), ("5".into(), true));
        assert!(catalogue.get(&choose(None, None).0).is_some());
    }

    #[test]
    fn settings_of_0_2_are_kept() {
        let text = r#"{"eat.configFileRemoteUrl":"","eat.default-config":".5"}"#;
        assert_eq!(serde_json::to_string(&serde_json::from_str::<Settings>(text).unwrap()).unwrap(), text);
    }
}
