//! Websites people name without an address, and how to search them directly.

use crate::reflex::encode;

/// Names as spoken, the address, and the search address with {} for the words ("" when it has none).
#[rustfmt::skip]
const SITES: &[(&[&str], &str, &str)] = &[
    (&["hugging face"], "huggingface.co", "huggingface.co/models?search={}"),
    (&["wikipedia", "wiki"], "wikipedia.org", "en.wikipedia.org/w/index.php?search={}"),
    (&["youtube", "you tube"], "youtube.com", "www.youtube.com/results?search_query={}"),
    (&["youtube music"], "music.youtube.com", "music.youtube.com/search?q={}"),
    (&["github", "git hub"], "github.com", "github.com/search?q={}&type=repositories"),
    (&["gitlab"], "gitlab.com", "gitlab.com/search?search={}"),
    (&["gmail", "google mail"], "mail.google.com", "mail.google.com/mail/u/0/#search/{}"),
    (&["google"], "google.com", "www.google.com/search?q={}"),
    (&["google maps"], "maps.google.com", "www.google.com/maps/search/{}"),
    (&["google drive"], "drive.google.com", "drive.google.com/drive/search?q={}"),
    (&["google scholar"], "scholar.google.com", "scholar.google.com/scholar?q={}"),
    (&["google images"], "images.google.com", "www.google.com/search?udm=2&q={}"),
    (&["google docs"], "docs.google.com", ""),
    (&["google calendar"], "calendar.google.com", ""),
    (&["google translate"], "translate.google.com", ""),
    (&["bing"], "bing.com", "www.bing.com/search?q={}"),
    (&["duckduckgo", "duck duck go"], "duckduckgo.com", "duckduckgo.com/?q={}"),
    (&["reddit"], "reddit.com", "www.reddit.com/search/?q={}"),
    (&["amazon"], "amazon.com", "www.amazon.com/s?k={}"),
    (&["ebay"], "ebay.com", "www.ebay.com/sch/i.html?_nkw={}"),
    (&["etsy"], "etsy.com", "www.etsy.com/search?q={}"),
    (&["walmart"], "walmart.com", "www.walmart.com/search?q={}"),
    (&["aliexpress", "ali express"], "aliexpress.com", ""),
    (&["ikea"], "ikea.com", "www.ikea.com/us/en/search/?q={}"),
    (&["lego"], "lego.com", "www.lego.com/en-us/search?q={}"),
    (&["bbc"], "bbc.com", "www.bbc.co.uk/search?q={}"),
    (&["cnn"], "cnn.com", "edition.cnn.com/search?q={}"),
    (&["new york times", "nytimes"], "nytimes.com", "www.nytimes.com/search?query={}"),
    (&["allrecipes", "all recipes"], "allrecipes.com", "www.allrecipes.com/search?q={}"),
    (&["internet archive"], "archive.org", "archive.org/search?query={}"),
    (&["itch io", "itch.io"], "itch.io", "itch.io/search?q={}"),
    (&["thingiverse"], "thingiverse.com", "www.thingiverse.com/search?q={}"),
    (&["instructables"], "instructables.com", "www.instructables.com/search/?q={}"),
    (&["hacker news"], "news.ycombinator.com", "hn.algolia.com/?q={}"),
    (&["netflix"], "netflix.com", "www.netflix.com/search?q={}"),
    (&["twitch"], "twitch.tv", "www.twitch.tv/search?term={}"),
    (&["spotify"], "open.spotify.com", "open.spotify.com/search/{}"),
    (&["soundcloud", "sound cloud"], "soundcloud.com", "soundcloud.com/search?q={}"),
    (&["twitter", "x"], "x.com", "x.com/search?q={}"),
    (&["bluesky", "blue sky"], "bsky.app", "bsky.app/search?q={}"),
    (&["instagram"], "instagram.com", ""),
    (&["facebook"], "facebook.com", ""),
    (&["whatsapp"], "web.whatsapp.com", ""),
    (&["discord"], "discord.com/app", ""),
    (&["tiktok", "tik tok"], "tiktok.com", "www.tiktok.com/search?q={}"),
    (&["pinterest"], "pinterest.com", "www.pinterest.com/search/pins/?q={}"),
    (&["linkedin", "linked in"], "linkedin.com", "www.linkedin.com/search/results/all/?keywords={}"),
    (&["stack overflow"], "stackoverflow.com", "stackoverflow.com/search?q={}"),
    (&["imdb"], "imdb.com", "www.imdb.com/find/?q={}"),
    (&["steam", "steam store"], "store.steampowered.com", "store.steampowered.com/search/?term={}"),
    (&["modrinth"], "modrinth.com", "modrinth.com/mods?q={}"),
    (&["curseforge", "curse forge"], "curseforge.com", "www.curseforge.com/minecraft/search?search={}"),
    (&["flathub"], "flathub.org", "flathub.org/apps/search?q={}"),
    (&["aur", "the aur"], "aur.archlinux.org", "aur.archlinux.org/packages?K={}"),
    (&["arch wiki"], "wiki.archlinux.org", "wiki.archlinux.org/index.php?search={}"),
    (&["ollama"], "ollama.com", "ollama.com/search?q={}"),
    (&["kaggle"], "kaggle.com", "www.kaggle.com/search?q={}"),
    (&["arxiv", "archive x"], "arxiv.org", "arxiv.org/search/?query={}&searchtype=all"),
    (&["pypi"], "pypi.org", "pypi.org/search/?q={}"),
    (&["npm"], "npmjs.com", "www.npmjs.com/search?q={}"),
    (&["crates io", "crates.io"], "crates.io", "crates.io/search?q={}"),
    (&["docker hub"], "hub.docker.com", "hub.docker.com/search?q={}"),
    (&["mdn"], "developer.mozilla.org", "developer.mozilla.org/en-US/search?q={}"),
    (&["urban dictionary"], "urbandictionary.com", "www.urbandictionary.com/define.php?term={}"),
    (&["goodreads"], "goodreads.com", "www.goodreads.com/search?q={}"),
    (&["chatgpt", "chat gpt"], "chatgpt.com", ""),
    (&["claude"], "claude.ai", ""),
    (&["gemini"], "gemini.google.com", ""),
    (&["outlook"], "outlook.com", ""),
    (&["paypal"], "paypal.com", ""),
    (&["chess com", "chess.com"], "chess.com", ""),
    (&["lichess"], "lichess.org", ""),
];

/// "The Hugging Face website" and "huggingface.co" are both hugging face.
fn entry(name: &str) -> Option<&'static (&'static [&'static str], &'static str, &'static str)> {
    let n = name.trim().to_lowercase();
    let n = n.strip_prefix("the ").unwrap_or(&n);
    let n = [" website", " web site", " site", " homepage", " home page"].iter().fold(n, |n, s| n.strip_suffix(s).unwrap_or(n));
    let bare = |s: &str| s.replace([' ', '-'], "");
    let b = bare(n);
    let b = b.trim_start_matches("https://").trim_start_matches("www.");
    SITES.iter().find(|s| s.1 == b || s.0.iter().any(|x| bare(x) == b))
}

pub fn home(name: &str) -> Option<&'static str> {
    entry(name).map(|s| s.1)
}

/// The site's own results page.
pub fn search(name: &str, words: &str) -> Option<String> {
    entry(name).filter(|s| !s.2.is_empty()).map(|s| format!("https://{}", s.2.replace("{}", &encode(words).replace('+', if s.2.contains("?") { "+" } else { "%20" }))))
}

/// Whether a sentence names one of them.
pub fn mentioned(said: &str) -> bool {
    let s = format!(" {} ", said.to_lowercase().replace(|c: char| !c.is_alphanumeric() && c != '.', " "));
    SITES.iter().flat_map(|s| s.0).any(|n| n.len() > 2 && s.contains(&format!(" {n} ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_as_people_say_them() {
        for n in ["hugging face", "Huggingface", "huggingface.co", "the Hugging Face website"] {
            assert_eq!(home(n), Some("huggingface.co"), "{n}");
        }
        assert_eq!(home("the breads page"), None);
        assert_eq!(search("spotify", "daft punk").unwrap(), "https://open.spotify.com/search/daft%20punk");
        assert!(mentioned("find a video on youtube") && !mentioned("press x"));
    }
}
