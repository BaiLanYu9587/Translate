use super::Conversation;
use crate::{config::Mode, prompt, store::Digest};
use sha2::{Digest as _, Sha256};
use whatlang::Lang;

pub(super) fn mode_scope(mode: &Mode, primary: Lang) -> Digest {
    digest(&[
        &mode.id.to_string(),
        mode.source.code(),
        mode.target.code(),
        primary.code(),
        &mode.style,
        mode.source_name.as_deref().unwrap_or(""),
        mode.target_name.as_deref().unwrap_or(""),
        mode.fallback_name.as_deref().unwrap_or(""),
    ])
}

pub(super) fn session_key(
    mode: &Mode,
    primary: Lang,
    conversation: &Conversation<'_>,
    scope: Digest,
) -> Digest {
    // Reuse history-v2 when the old fallback and the new primary are the same.
    let legacy = digest(&[
        if conversation.persistent {
            "history-v2"
        } else {
            "window-instance-v1"
        },
        conversation.identity,
        conversation.title,
        &mode.id.to_string(),
        mode.source.code(),
        mode.target.code(),
        primary.code(),
        &mode.style,
    ]);
    if conversation.persistent {
        legacy
    } else {
        let mut hasher = Sha256::new();
        hasher.update(legacy);
        hasher.update(scope);
        hasher.finalize().into()
    }
}

pub(super) fn translation_key(mode: &Mode, direction: prompt::Direction, rendered: &str) -> Digest {
    // Short custom templates may omit both the role and the primary language.
    let namespace = if direction.primary == mode.source {
        "translation-v2"
    } else {
        direction.primary.code()
    };
    digest(&[
        namespace,
        &mode.id.to_string(),
        &mode.style,
        direction.source.map_or("unknown", |lang| lang.code()),
        direction.target.code(),
        rendered,
    ])
}

pub(super) fn digest(parts: &[&str]) -> Digest {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().into()
}
