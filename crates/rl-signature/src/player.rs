//! Id, variant and region from a player script URL (the counterpart of the 13-variant table in
//! yt-cipher `src/player.ts`; the code is ours). No network: builds URLs, the caller downloads.

/// Player variant. `name()` uses the same names as the ejs test layout (cache file `<id>-<name>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlayerVariant {
    Ias,
    IasTcc,
    IasTce,
    Es5,
    Es6,
    Es6Tcc,
    Es6Tce,
    Tv,
    TvEs6,
    Phone,
    House,
}

impl PlayerVariant {
    pub const ALL: [PlayerVariant; 11] = [
        PlayerVariant::Ias,
        PlayerVariant::IasTcc,
        PlayerVariant::IasTce,
        PlayerVariant::Es5,
        PlayerVariant::Es6,
        PlayerVariant::Es6Tcc,
        PlayerVariant::Es6Tce,
        PlayerVariant::Tv,
        PlayerVariant::TvEs6,
        PlayerVariant::Phone,
        PlayerVariant::House,
    ];

    /// ejs `test/tests.ts` names (`main`, `tcc`, `es6`, `tv`, `phone`…).
    pub fn name(self) -> &'static str {
        match self {
            PlayerVariant::Ias => "main",
            PlayerVariant::IasTcc => "tcc",
            PlayerVariant::IasTce => "tce",
            PlayerVariant::Es5 => "es5",
            PlayerVariant::Es6 => "es6",
            PlayerVariant::Es6Tcc => "es6_tcc",
            PlayerVariant::Es6Tce => "es6_tce",
            PlayerVariant::Tv => "tv",
            PlayerVariant::TvEs6 => "tv_es6",
            PlayerVariant::Phone => "phone",
            PlayerVariant::House => "house",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    /// Path after `/s/player/<id>/`.
    pub fn path(self, region: &str) -> String {
        match self {
            PlayerVariant::Ias => format!("player_ias.vflset/{region}/base.js"),
            PlayerVariant::IasTcc => format!("player_ias_tcc.vflset/{region}/base.js"),
            PlayerVariant::IasTce => format!("player_ias_tce.vflset/{region}/base.js"),
            PlayerVariant::Es5 => format!("player_es5.vflset/{region}/base.js"),
            PlayerVariant::Es6 => format!("player_es6.vflset/{region}/base.js"),
            PlayerVariant::Es6Tcc => format!("player_es6_tcc.vflset/{region}/base.js"),
            PlayerVariant::Es6Tce => format!("player_es6_tce.vflset/{region}/base.js"),
            PlayerVariant::Tv => "tv-player-ias.vflset/tv-player-ias.js".into(),
            PlayerVariant::TvEs6 => "tv-player-es6.vflset/tv-player-es6.js".into(),
            PlayerVariant::Phone => format!("player-plasma-ias-phone-{region}.vflset/base.js"),
            PlayerVariant::House => format!("house_brand_player.vflset/{region}/base.js"),
        }
    }
}

/// A player script.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Player {
    /// 8-character id (e.g. `edc3ba07`).
    pub id: String,
    pub variant: PlayerVariant,
    /// `en_US`, `tr_TR`… (`None` for variants without a region).
    pub region: Option<String>,
}

impl Player {
    /// Full URL (`https://www.youtube.com/s/player/…`) or just the path. An unknown variant falls
    /// back to `main` (player_ias), like yt-cipher.
    pub fn from_url(url: &str) -> Result<Player, String> {
        let path = match url.find("://") {
            Some(i) => {
                let rest = &url[i + 3..];
                rest.find('/').map(|j| &rest[j..]).unwrap_or("")
            }
            None => url,
        };
        let path = path.split(['?', '#']).next().unwrap_or("");
        let parts: Vec<&str> = path.split('/').collect();
        let i = parts
            .iter()
            .position(|p| *p == "player")
            .filter(|i| i + 1 < parts.len())
            .ok_or_else(|| format!("not a player URL: {url}"))?;
        let id = parts[i + 1];
        if id.len() != 8 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(format!("player id must be 8 characters: {id}"));
        }
        let variant_path = parts[i + 2..].join("/");
        let (variant, region) = detect_variant(&variant_path).unwrap_or((PlayerVariant::Ias, None));
        Ok(Player {
            id: id.to_owned(),
            variant,
            region,
        })
    }

    pub fn new(id: &str, variant: PlayerVariant) -> Player {
        Player {
            id: id.to_owned(),
            variant,
            region: None,
        }
    }

    /// Download URL (`en_US` if there is no region).
    pub fn url(&self) -> String {
        format!(
            "https://www.youtube.com/s/player/{}/{}",
            self.id,
            self.variant.path(self.region.as_deref().unwrap_or("en_US"))
        )
    }

    /// Cache key: `<id>-<variant>`, plus `-<region>` if the region is not `en_US`.
    pub fn key(&self) -> String {
        match self.region.as_deref() {
            Some(r) if r != "en_US" => format!("{}-{}-{r}", self.id, self.variant.name()),
            _ => format!("{}-{}", self.id, self.variant.name()),
        }
    }
}

fn region_valid(r: &str) -> bool {
    !r.is_empty() && r.bytes().all(|c| c.is_ascii_alphabetic() || c == b'_')
}

fn detect_variant(path: &str) -> Option<(PlayerVariant, Option<String>)> {
    use PlayerVariant as T;
    match path {
        "tv-player-ias.vflset/tv-player-ias.js" => return Some((T::Tv, None)),
        "tv-player-es6.vflset/tv-player-es6.js" => return Some((T::TvEs6, None)),
        _ => {}
    }
    if let Some(r) = path
        .strip_prefix("player-plasma-ias-phone-")
        .and_then(|g| g.strip_suffix(".vflset/base.js"))
        .filter(|r| region_valid(r))
    {
        return Some((T::Phone, Some(r.to_owned())));
    }
    let (prefix, region) = path.strip_suffix("/base.js")?.split_once(".vflset/")?;
    if !region_valid(region) {
        return None;
    }
    // Embedded variants map to the ias/es6 script in yt-cipher.
    let variant = match prefix {
        "player_ias" | "player_embed" => T::Ias,
        "player_ias_tcc" => T::IasTcc,
        "player_ias_tce" => T::IasTce,
        "player_es5" => T::Es5,
        "player_es6" | "player_embed_es6" => T::Es6,
        "player_es6_tcc" => T::Es6Tcc,
        "player_es6_tce" => T::Es6Tce,
        "house_brand_player" => T::House,
        _ => return None,
    };
    Some((variant, Some(region.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing() {
        let o = Player::from_url(
            "https://www.youtube.com/s/player/edc3ba07/player_ias.vflset/tr_TR/base.js",
        )
        .unwrap();
        assert_eq!(o.id, "edc3ba07");
        assert_eq!(o.variant, PlayerVariant::Ias);
        assert_eq!(o.key(), "edc3ba07-main-tr_TR");
        let tv =
            Player::from_url("/s/player/316b61b4/tv-player-ias.vflset/tv-player-ias.js").unwrap();
        assert_eq!(tv.key(), "316b61b4-tv");
        assert_eq!(
            tv.url(),
            "https://www.youtube.com/s/player/316b61b4/tv-player-ias.vflset/tv-player-ias.js"
        );
        let t = Player::from_url(
            "https://www.youtube.com/s/player/74edf1a3/player-plasma-ias-phone-en_US.vflset/base.js",
        )
        .unwrap();
        assert_eq!(t.key(), "74edf1a3-phone");
        let g = Player::from_url(
            "https://www.youtube.com/s/player/74edf1a3/player_embed_es6.vflset/en_US/base.js",
        )
        .unwrap();
        assert_eq!(
            g.url(),
            "https://www.youtube.com/s/player/74edf1a3/player_es6.vflset/en_US/base.js"
        );
        let unknown = Player::from_url("https://www.youtube.com/s/player/74edf1a3/x.js").unwrap();
        assert_eq!(unknown.key(), "74edf1a3-main");
        assert!(Player::from_url("https://www.youtube.com/s/player/short/x.js").is_err());
        assert!(Player::from_url("https://www.youtube.com/watch?v=x").is_err());
        for t in PlayerVariant::ALL {
            assert_eq!(PlayerVariant::from_name(t.name()), Some(t));
        }
    }
}
