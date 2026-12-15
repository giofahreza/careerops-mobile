use axum::Json;
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct VersionResponse {
    version: String,
    #[serde(rename = "coreVersion")]
    core_version: String,
    channel: String,
    sha: String,
}

pub(crate) async fn get_version() -> Json<VersionResponse> {
    let core_version = env!("CARGO_PKG_VERSION").to_owned();
    let channel = release_channel(&core_version).to_owned();
    Json(VersionResponse {
        version: format!("rust {core_version}"),
        core_version,
        channel,
        sha: option_env!("CAREER_OPS_GIT_SHA")
            .unwrap_or_default()
            .to_owned(),
    })
}

fn release_channel(version: &str) -> &str {
    if let Some((_, suffix)) = version.split_once('-') {
        let suffix = suffix.to_ascii_lowercase();
        for channel in ["rc", "beta", "alpha", "next"] {
            if suffix.starts_with(channel)
                && suffix[channel.len()..]
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_ascii_alphanumeric())
            {
                return channel;
            }
        }
    }
    if version.starts_with("0.") {
        "alpha"
    } else {
        "stable"
    }
}

#[cfg(test)]
mod tests {
    use super::release_channel;

    #[test]
    fn pre_release_channel_precedes_the_zero_major_alpha_fallback() {
        assert_eq!(release_channel("1.2.3-RC.1"), "rc");
        assert_eq!(release_channel("1.2.3-beta"), "beta");
        assert_eq!(release_channel("1.2.3-alpha.2"), "alpha");
        assert_eq!(release_channel("1.2.3-next"), "next");
        assert_eq!(release_channel("0.19.0"), "alpha");
        assert_eq!(release_channel("1.41.0"), "stable");
        assert_eq!(release_channel("1.41.0-preview"), "stable");
    }
}
