use axum::http::{header, HeaderMap};
use mediatype::{MediaType, MediaTypeList};

/// When PNG is eligible the choice can depend on the source's alpha channel.
/// Keeping both outcomes lets the handler look up concrete variants before I/O.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AutoFormats {
    pub opaque: Option<&'static str>,
    pub with_alpha: Option<&'static str>,
}

impl AutoFormats {
    pub fn for_source(self, has_alpha: bool) -> Option<&'static str> {
        if has_alpha {
            self.with_alpha
        } else {
            self.opaque
        }
    }
}

pub(crate) async fn negotiate_format(headers: &HeaderMap) -> AutoFormats {
    static FORMATS: tokio::sync::OnceCell<(bool, bool)> = tokio::sync::OnceCell::const_new();
    let &(avif, webp) = FORMATS
        .get_or_init(|| async {
            let span = tracing::Span::current();
            tokio::task::spawn_blocking(move || {
                span.in_scope(|| (super::avif_supported(), super::webp_supported()))
            })
            .await
            .expect("encoder capability probe panicked")
        })
        .await;
    let values = headers.get_all(header::ACCEPT);
    let ranges = values.iter().filter_map(|v| v.to_str().ok());
    let default = (!headers.contains_key(header::ACCEPT)).then_some("*/*");
    select_formats(ranges.chain(default), avif, webp)
}

fn select_formats<'a>(
    values: impl Iterator<Item = &'a str>,
    avif: bool,
    webp: bool,
) -> AutoFormats {
    // Ties retain the first eligible encoder in server preference order.
    let encoders = [
        ("avif", avif),
        ("webp", webp),
        ("png", true),
        ("jpeg", true),
    ];
    let mut exact = [None; 4];
    let mut image_wildcard = None;
    let mut wildcard = None;
    for range in values.flat_map(MediaTypeList::new).flatten() {
        let Some(q) = quality(&range) else { continue };
        if range.suffix.is_some() {
            continue;
        }
        let slot = if range.ty == "*" && range.subty == "*" {
            &mut wildcard
        } else if range.ty != "image" {
            continue;
        } else if range.subty == "*" {
            &mut image_wildcard
        } else if let Some(i) = encoders.iter().position(|(fmt, _)| range.subty == *fmt) {
            &mut exact[i]
        } else {
            continue;
        };
        *slot = (*slot).max(Some(q));
    }

    let best = |has_alpha: bool| {
        let mut selected = None;
        let mut best_q = 0;
        for ((fmt, available), q) in encoders.into_iter().zip(exact) {
            if !available || (fmt == "png" && !has_alpha) {
                continue;
            }
            // FR-15 uses a legacy fallback for clients that only advertise wildcards.
            let q = match fmt {
                "jpeg" | "png" => q.or(image_wildcard).or(wildcard),
                _ => q,
            }
            .unwrap_or(0);
            if q > best_q {
                selected = Some(fmt);
                best_q = q;
            }
        }
        selected
    };
    AutoFormats {
        opaque: best(false),
        with_alpha: best(true),
    }
}

/// The response media types have no parameters. Only a weight can match.
/// Parse RFC 9110 qvalues as thousandths so ties and exclusions are exact.
fn quality(range: &MediaType<'_>) -> Option<u16> {
    let value = match range.params.as_ref() {
        [] => return Some(1000),
        [(name, value)] if name == "q" => value.as_str(),
        _ => return None,
    };
    let (whole, frac) = value.split_once('.').unwrap_or((value, ""));
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match whole {
        "1" if frac.bytes().all(|b| b == b'0') => Some(1000),
        "0" => Some(
            frac.bytes()
                .zip([100, 10, 1])
                .map(|(b, weight)| u16::from(b - b'0') * weight)
                .sum(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn highest_quality_wins_and_server_breaks_ties() {
        for (accept, expected) in [
            ("image/jpeg, image/webp, IMAGE/AVIF", "avif"),
            ("image/avif;q=0.9, image/webp", "webp"),
            ("image/webp;q=0.999, image/jpeg;q=1.000", "jpeg"),
            ("image/webp;q=0, image/*", "jpeg"),
            ("image/avif;q=0.9, image/webp;q=0.7, */*", "jpeg"),
            ("image/avif;profile=\"x,image/webp\", image/jpeg", "jpeg"),
            ("image/jpeg;q=0.01, image/webp;q=bogus", "jpeg"),
        ] {
            assert_eq!(
                select_formats([accept].into_iter(), true, true).opaque,
                Some(expected),
                "{accept}"
            );
        }
    }

    #[test]
    fn wildcard_specificity_and_encoder_availability() {
        let formats = select_formats(["image/avif, image/webp, */*"].into_iter(), false, false);
        assert_eq!(formats.opaque, Some("jpeg"));
        assert_eq!(formats.with_alpha, Some("png"));
        let formats = select_formats(
            ["image/jpeg;q=0, image/*;q=0, */*, image/png"].into_iter(),
            true,
            true,
        );
        assert_eq!(formats.opaque, None);
        assert_eq!(formats.with_alpha, Some("png"));
        let formats = select_formats(["image/avif, image/webp"].into_iter(), false, true);
        assert_eq!(formats.opaque, Some("webp"));
    }

    proptest! {
        #[test]
        fn auto_never_selects_an_excluded_or_unavailable_encoder(
            q in prop::array::uniform4(0u16..1000),
            avif in any::<bool>(), webp in any::<bool>(), has_alpha in any::<bool>(),
        ) {
            let formats = ["avif", "webp", "png", "jpeg"];
            let available = [avif, webp, has_alpha, true];
            let accept = formats.iter().zip(q).map(|(fmt, q)| format!("image/{fmt};q=0.{q:03}"))
                .collect::<Vec<_>>().join(", ");
            let selected = select_formats([accept.as_str()].into_iter(), avif, webp).for_source(has_alpha);
            let best = (0..4).filter(|&i| available[i]).map(|i| q[i]).max().unwrap();
            let expected = (0..4).find(|&i| available[i] && q[i] == best && best > 0);
            prop_assert_eq!(selected, expected.map(|i| formats[i]));
        }
    }
}
