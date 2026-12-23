use anyhow::Result;
use grammers_client::message::Message;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;

use crate::context::Ctx;
use crate::markdown::{escape, escape_code, escape_url};
use crate::util::http_get;

const NOT_FOUND: &str = "No ip/domain to look up was found ...";

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Info {
    pub status: String,
    pub country: String,
    pub country_code: String,
    pub region_name: String,
    pub city: String,
    pub lat: f64,
    pub lon: f64,
    pub isp: String,
    pub org: String,
    pub r#as: String,
    pub mobile: bool,
    pub proxy: bool,
    pub hosting: bool,
    pub query: String,
}

/// Look up an address or domain, or our own address if empty.
pub async fn lookup(target: &str) -> Result<Option<Info>> {
    let body = http_get(&format!(
        "http://ip-api.com/json/{}?fields=status,country,countryCode,regionName,city,lat,lon,isp,org,as,mobile,proxy,\
         hosting,query",
        utf8_percent_encode(target, NON_ALPHANUMERIC)
    ))
    .await?;
    let info: Info = serde_json::from_slice(&body)?;
    Ok(Some(info).filter(|info| info.status == "success"))
}

pub async fn run(ctx: &Ctx) -> Result<()> {
    let argument = match &ctx.reply {
        Some(reply) if ctx.args.is_empty() => first_entity(reply),
        _ => ctx.args.clone(),
    };
    let target = extract_target(&argument);
    if target.is_empty() {
        return ctx.edit(NOT_FOUND).await;
    }
    ctx.edit("Searching...").await?;
    match lookup(&target).await? {
        Some(info) => ctx.edit(&format_info(&target, &info)).await,
        None => ctx.edit(NOT_FOUND).await,
    }
}

fn first_entity(message: &Message) -> String {
    let Some(entity) = message.fmt_entities().and_then(|entities| entities.first()) else {
        return String::new();
    };
    let units = message.text().encode_utf16().skip(entity.offset().max(0) as usize);
    String::from_utf16_lossy(&units.take(entity.length().max(0) as usize).collect::<Vec<_>>())
}

/// The host of a URL, `host:port` or bare host or address.
fn extract_target(argument: &str) -> String {
    let argument = argument.trim();
    let has_scheme = argument.contains("://");
    let rest = argument.split_once("://").map_or(argument, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    if let Some((address, _)) = host.strip_prefix('[').and_then(|host| host.split_once(']')) {
        return address.to_ascii_lowercase();
    }
    let is_ipv6 = !has_scheme && host.matches(':').count() > 1;
    let host = if is_ipv6 { host } else { host.split(':').next().unwrap_or_default() };
    host.to_ascii_lowercase()
}

fn format_info(target: &str, info: &Info) -> String {
    let mut lines = vec![format!("Target: `{}`", escape_code(target))];
    if info.query != target {
        lines.push(format!("Resolved address: `{}`", escape_code(&info.query)));
    }
    let region = [&info.country, &info.region_name, &info.city].map(|part| escape_code(part)).join(" - ");
    lines.push(format!("Region: `{region}`"));
    lines.push(format!("Coordinates: `{},{}`", info.lat, info.lon));
    lines.push(format!("ISP: `{}`", escape_code(&info.isp)));
    if !info.org.is_empty() {
        lines.push(format!("Organization: `{}`", escape_code(&info.org)));
    }
    if let Some(asn) = info.r#as.split_whitespace().next() {
        lines.push(format!("[{}](https://bgp.he.net/{})", escape(&info.r#as), escape_url(asn)));
    }
    for (is, kind) in [(info.mobile, "cellular/mobile data"), (info.proxy, "proxy"), (info.hosting, "datacenter")] {
        if is {
            lines.push(format!("This IP may be a **{kind} IP**"));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        for (argument, target) in [
            ("1.1.1.1", "1.1.1.1"),
            ("1.1.1.1:53", "1.1.1.1"),
            ("Example.com/path?q", "example.com"),
            ("https://user:pw@Example.com:8443/x", "example.com"),
            ("https://[2001:DB8::1]:443/", "2001:db8::1"),
            ("2001:db8::1", "2001:db8::1"),
            ("[::1]:80", "::1"),
            ("::ffff:1.2.3.4", "::ffff:1.2.3.4"),
            ("  ", ""),
        ] {
            assert_eq!(extract_target(argument), target);
        }
    }

    #[test]
    fn formatting() {
        let body = r#"{"status":"success","country":"A","regionName":"B","city":"C","lat":1.5,"lon":-2,
                       "isp":"I","org":"","as":"AS13335 X, Inc.","hosting":true,"query":"1.1.1.1"}"#;
        assert_eq!(
            format_info("one.one", &serde_json::from_str(body).unwrap()),
            "Target: `one.one`\nResolved address: `1.1.1.1`\nRegion: `A - B - C`\nCoordinates: `1.5,-2`\nISP: `I`\n\
             [AS13335 X, Inc.](https://bgp.he.net/AS13335)\nThis IP may be a **datacenter IP**"
        );
    }
}
