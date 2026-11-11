use gpui::{AssetSource, SharedString};
use protocol::Network;
use std::borrow::Cow;

macro_rules! assets {
    ($($path:literal),* $(,)?) => {
        const ASSETS: &[(&str, &[u8])] = &[
            $(($path, include_bytes!(concat!("../../assets/", $path)))),*
        ];
    };
}

assets!(
    "brand/tinyclient.svg",
    "networks/telegram.svg",
    "networks/discord.svg",
    "networks/slack.svg",
    "networks/microsoft-teams.svg",
    "networks/signal.svg",
    "networks/messages.svg",
    "networks/tiny.svg",
    "networks/tiny-mark.svg",
    // The phone's call screen (`gui/call/phone`).
    "icons/audio-lines.svg",
    "icons/bluetooth.svg",
    "icons/hand.svg",
    "icons/monitor-off.svg",
    "icons/smartphone.svg",
    "icons/switch-camera.svg",
    "icons/video-off.svg",
    "icons/arrow-down.svg",
    "icons/arrow-left.svg",
    "icons/arrow-right.svg",
    "icons/arrow-up-right.svg",
    "icons/at-sign.svg",
    "icons/badge-check.svg",
    "icons/bell-off.svg",
    "icons/bell.svg",
    "icons/bookmark.svg",
    "icons/building-2.svg",
    "icons/calendar.svg",
    "icons/check-check.svg",
    "icons/check.svg",
    "icons/chevron-down.svg",
    "icons/chevron-left.svg",
    "icons/chevron-right.svg",
    "icons/chevron-up.svg",
    "icons/circle-alert.svg",
    "icons/circle-plus.svg",
    "icons/clock.svg",
    "icons/command.svg",
    "icons/copy.svg",
    "icons/corner-down-right.svg",
    "icons/corner-up-left.svg",
    "icons/download.svg",
    "icons/ellipsis.svg",
    "icons/external-link.svg",
    "icons/eye-off.svg",
    "icons/file.svg",
    "icons/grip-vertical.svg",
    "icons/hard-drive.svg",
    "icons/hash.svg",
    "icons/headphone-off.svg",
    "icons/headphones.svg",
    "icons/image.svg",
    "icons/inbox.svg",
    "icons/info.svg",
    "icons/key.svg",
    "icons/link.svg",
    "icons/list.svg",
    "icons/lock.svg",
    "icons/log-in.svg",
    "icons/log-out.svg",
    "icons/mail.svg",
    "icons/megaphone.svg",
    "icons/message-circle.svg",
    "icons/message-square.svg",
    "icons/messages-square.svg",
    "icons/mic-off.svg",
    "icons/mic.svg",
    "icons/minus.svg",
    "icons/monitor-up.svg",
    "icons/maximize.svg",
    "icons/minimize.svg",
    "icons/panel-bottom.svg",
    "icons/panel-left.svg",
    "icons/paperclip.svg",
    "icons/pencil.svg",
    "icons/phone-incoming.svg",
    "icons/phone-missed.svg",
    "icons/phone-off.svg",
    "icons/phone-outgoing.svg",
    "icons/phone.svg",
    "icons/picture-in-picture-2.svg",
    "icons/pin.svg",
    "icons/play.svg",
    "icons/plus.svg",
    "icons/radio.svg",
    "icons/refresh-cw.svg",
    "icons/reply.svg",
    "icons/rotate-ccw.svg",
    "icons/search.svg",
    "icons/send-horizontal.svg",
    "icons/settings.svg",
    "icons/smile-plus.svg",
    "icons/smile.svg",
    "icons/square-pen.svg",
    "icons/square.svg",
    "icons/star.svg",
    "icons/sun-moon.svg",
    "icons/trash-2.svg",
    "icons/triangle-alert.svg",
    "icons/user.svg",
    "icons/users.svg",
    "icons/video.svg",
    "icons/volume-2.svg",
    "icons/volume-x.svg",
    "icons/wifi-off.svg",
    "icons/x.svg",
    "icons/arrow-right-left.svg",
    "icons/ban.svg",
    "icons/bot.svg",
    "icons/crown.svg",
    "icons/folder-plus.svg",
    "icons/server.svg",
    "icons/shield.svg",
    "icons/signal.svg",
    "icons/timer.svg",
    "icons/upload.svg",
    "icons/user-plus.svg",
    "icons/user-x.svg",
);

/// The icons, compiled in. Nothing is read from disk or fetched at run time.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let (path, points) = match path.split_once('@') {
            Some((path, points)) => (path, points.parse::<f32>().ok()),
            None => (path, None),
        };
        let found = ASSETS.iter().find(|(name, _)| *name == path).map(|(_, bytes)| *bytes);
        Ok(match (found, points) {
            (Some(bytes), Some(points)) if path.starts_with("icons/") => Some(stroked(bytes, points)),
            (Some(bytes), Some(points)) => Some(sized(bytes, points)),
            (found, _) => found.map(Cow::Borrowed),
        })
    }

    /// Every path [`load`](Self::load) answers, sized ones included. gpui-ce builds its registry
    /// once from this list and then looks paths up exactly, so a `name@size` that is not listed
    /// draws nothing: that is how every icon went blank after the move to gpui-ce. The sized
    /// entries load on demand, so listing them costs only their keys.
    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut out = Vec::new();
        for (name, _) in ASSETS {
            if name.starts_with(path) {
                out.push((*name).into());
            }
            if name.ends_with(".svg") {
                for points in SIZES {
                    let sized = format!("{name}@{points}");
                    if sized.starts_with(path) {
                        out.push(sized.into());
                    }
                }
            }
        }
        Ok(out)
    }
}

/// The sizes, in whole points, an SVG can be asked for. A phone at 200% text draws a 24 pt glyph
/// at 48, so the top leaves room.
const SIZES: std::ops::RangeInclusive<u32> = 1..=160;

/// The listed size nearest `points`.
fn points_key(points: f32) -> u32 {
    (points.round() as u32).clamp(*SIZES.start(), *SIZES.end())
}

/// The network's icon, to be drawn `points` across.
///
/// GPUI rasterizes an image at the size the SVG declares, not the size it is drawn. These icons
/// declare 512 units, which made a 2048 pixel texture per icon that was then shrunk to a blur. The
/// size in the path makes [`Assets`] declare the drawn size instead.
pub fn network_asset(network: Network, points: f32) -> SharedString {
    let name = match network {
        Network::Telegram => "telegram",
        Network::Discord => "discord",
        Network::Slack => "slack",
        Network::Teams => "microsoft-teams",
        Network::Signal => "signal",
        Network::Messages => "messages",
        // Not in `ASSETS` yet, so it draws nothing until its mark is added.
        Network::GoogleChat => "google-chat",
        Network::Tiny => "tiny",
    };
    format!("networks/{name}.svg@{}", points_key(points.ceil())).into()
}

/// The network's mark in one color, to be drawn `points` across as a mask. The same file as
/// [`network_asset`] except for Tiny, whose full mark is a filled plate: as a mask that is a
/// plain square, so its mark is the bubble with the ts cut out.
pub fn network_mark_asset(network: Network, points: f32) -> SharedString {
    match network {
        Network::Tiny => format!("networks/tiny-mark.svg@{}", points_key(points.ceil())).into(),
        network => network_asset(network, points),
    }
}

/// tinyclient's own mark, to be drawn `points` across. Its own file, not the Tiny server's
/// `networks/tiny.svg`, so the two can part.
pub fn brand_asset(points: f32) -> SharedString {
    format!("brand/tinyclient.svg@{}", points_key(points.ceil())).into()
}

/// The same SVG, declaring a size that fits `points` square and keeps its shape.
///
/// A source that already has `width` and `height` cannot be given a second pair. The parser
/// rejects the duplicate and the rail draws an empty button, which is how the Tiny server mark
/// disappeared.
fn sized(bytes: &'static [u8], points: f32) -> Cow<'static, [u8]> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Cow::Borrowed(bytes);
    };
    let Some(open) = text.find("<svg") else {
        return Cow::Borrowed(bytes);
    };
    let Some(end) = text[open..].find('>') else {
        return Cow::Borrowed(bytes);
    };
    let tag_end = open + end;
    let (wide, tall) = view_box(text).unwrap_or((1., 1.));
    let scale = points / wide.max(tall);
    let tag = without_size(&text[open..tag_end]);
    Cow::Owned(
        format!(
            "{}{} width=\"{}\" height=\"{}\">{}",
            &text[..open],
            tag,
            wide * scale,
            tall * scale,
            &text[tag_end + 1..]
        )
        .into_bytes(),
    )
}

/// Removes root `width` and `height` so [`sized`] can set the drawn size once.
fn without_size(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut rest = tag;
    loop {
        let width_at = rest.find(" width=\"");
        let height_at = rest.find(" height=\"");
        let Some(at) = width_at.into_iter().chain(height_at).min() else {
            out.push_str(rest);
            return out;
        };
        let key = if width_at == Some(at) { " width=\"" } else { " height=\"" };
        out.push_str(&rest[..at]);
        let value = at + key.len();
        let Some(end) = rest[value..].find('"') else {
            out.push_str(&rest[at..]);
            return out;
        };
        rest = &rest[value + end + 1..];
    }
}

fn view_box(text: &str) -> Option<(f32, f32)> {
    let rest = &text[text.find("viewBox=\"")? + "viewBox=\"".len()..];
    let mut numbers = rest[..rest.find('"')?]
        .split([' ', ','])
        .filter_map(|number| number.parse::<f32>().ok());
    let (_, _, wide, tall) = (numbers.next()?, numbers.next()?, numbers.next()?, numbers.next()?);
    (wide > 0. && tall > 0.).then_some((wide, tall))
}

/// A glyph's path for being drawn `points` across (see [`stroked`]).
pub fn glyph_asset(name: &str, points: f32) -> SharedString {
    format!("{name}@{}", points_key(points)).into()
}

/// The same glyph with its stroke set so that it draws 1.5 points wide at `points` across. GPUI
/// cannot restyle an SVG's stroke, and Lucide's 2 units on a 24 grid would be 1.2 points at 14
/// and 1.7 at 20.
fn stroked(bytes: &'static [u8], points: f32) -> Cow<'static, [u8]> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Cow::Borrowed(bytes);
    };
    let width = format!("stroke-width=\"{}\"", 1.5 * 24. / points.max(1.));
    Cow::Owned(text.replacen("stroke-width=\"2\"", &width, 1).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::sized;

    fn root(bytes: &[u8]) -> String {
        let text = std::str::from_utf8(bytes).unwrap();
        text[..text.find('>').unwrap()].to_owned()
    }

    #[test]
    fn a_sized_icon_declares_its_drawn_size_once() {
        let tiny = root(&sized(include_bytes!("../../assets/networks/tiny.svg"), 24.));
        assert_eq!(tiny.matches("width=").count(), 1, "{tiny}");
        assert_eq!(tiny.matches("height=").count(), 1, "{tiny}");
        assert!(tiny.contains("width=\"24\""), "{tiny}");
        let discord = root(&sized(include_bytes!("../../assets/networks/discord.svg"), 24.));
        assert_eq!(discord.matches("width=").count(), 1, "{discord}");
        assert_eq!(discord.matches("height=").count(), 1, "{discord}");
    }

    /// Through gpui-ce's own registry, which answers only listed paths: the sized paths the views
    /// ask for must all resolve, fractional phone sizes included.
    #[test]
    fn every_sized_path_the_views_ask_for_resolves_in_the_registry() {
        use super::{brand_asset, glyph_asset, network_asset, Assets};
        let registry = gpui::AssetRegistry::from(Assets);
        let mut paths = vec![brand_asset(56.), brand_asset(96.)];
        for network in [protocol::Network::Discord, protocol::Network::Slack, protocol::Network::Tiny] {
            paths.push(network_asset(network, 32.));
            paths.push(network_asset(network, 14.5));
        }
        for points in [12., 14., 15.5, 22., 33., 48.] {
            paths.push(glyph_asset("icons/inbox.svg", points));
            paths.push(glyph_asset("icons/x.svg", points));
        }
        for path in paths {
            assert!(registry.load(&path).is_some(), "{path} is not in the registry");
        }
        assert!(registry.load("icons/inbox.svg").is_some());
    }
}
