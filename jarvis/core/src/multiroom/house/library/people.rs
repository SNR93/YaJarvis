//! Люди передаются по постоянному ID. Имя не используется как ключ ни голоса, ни личной памяти.
use super::replica::{fingerprint, ordered};
use crate::{
    bio::{ArchivedSample, BioStore, MAX_SAMPLES, Voiceprint, valid_name},
    memory::{Memory, profile_lines},
    web::App,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
};

type Rows = BTreeMap<String, Value>;
const MAX_PEOPLE: usize = 128;
const MAX_MODELS: usize = 8;
const MAX_DIM: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Person {
    name: String,
    profile_id: String,
    disabled: bool,
    memory: bool,
    auto_assistant: bool,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn dossier(root: &Arc<Memory>, id: &str) -> Arc<Memory> {
    root.scoped(Some(&format!("person/{id}")))
}

fn snapshot_with_profiles(
    people: &[Voiceprint],
    profiles: &[crate::settings::Profile],
    voices: bool,
    memory: Option<&Arc<Memory>>,
) -> io::Result<Rows> {
    let mut rows = Rows::new();
    rows.insert("profiles".into(), serde_json::to_value(profiles)?);
    for p in people.iter().filter(|p| !p.local_only) {
        let id = &p.id;
        if !identifier(id)
            || rows
                .insert(
                    format!("person/{id}"),
                    serde_json::to_value(Person {
                        name: p.name.clone(),
                        profile_id: p.profile_id.clone(),
                        disabled: p.disabled,
                        memory: p.memory,
                        auto_assistant: p.auto_assistant,
                    })?,
                )
                .is_some()
        {
            return Err(invalid());
        }
        if voices {
            let active = p
                .sample_ids
                .iter()
                .zip(&p.embeddings)
                .map(|(id, emb)| ArchivedSample {
                    id: id.clone(),
                    emb: emb.clone(),
                    model: p.model.clone(),
                });
            for sample in active.chain(p.archive.iter().flatten().cloned()) {
                let key = format!("voice/{id}/{}", sample.id);
                if rows.insert(key, serde_json::to_value(sample)?).is_some() {
                    return Err(invalid());
                }
            }
        }
        if let Some(root) = memory {
            for line in dossier(root, id).facts().lines() {
                let key = format!("fact/{id}/{}", fingerprint(line.as_bytes()));
                rows.insert(key, Value::String(line.to_owned()));
            }
        }
    }
    Ok(rows)
}

fn snapshot(people: &[Voiceprint], voices: bool, memory: Option<&Arc<Memory>>) -> io::Result<Rows> {
    snapshot_with_profiles(people, &[], voices, memory)
}

fn memory(app: &App, facts: bool) -> io::Result<Option<&Arc<Memory>>> {
    if !facts {
        return Ok(None);
    }
    app.engine
        .tools
        .memory
        .as_ref()
        .filter(|m| m.enabled())
        .map(Some)
        .ok_or_else(invalid)
}

pub(super) fn capture(app: &App, voices: bool, facts: bool) -> io::Result<Rows> {
    let profiles = app.store.with(|s| s.profiles.clone());
    snapshot_with_profiles(&app.bio.snapshot(), &profiles, voices, memory(app, facts)?)
}

#[derive(Default)]
struct Incoming {
    person: Option<Person>,
    models: BTreeMap<String, Vec<ArchivedSample>>,
    facts: BTreeMap<String, String>,
}

fn parse(
    rows: &Rows,
    voices: bool,
    facts: bool,
) -> io::Result<(BTreeMap<String, Incoming>, Vec<crate::settings::Profile>)> {
    let mut people = BTreeMap::<String, Incoming>::new();
    let mut profiles = None;
    for (key, value) in rows {
        if key == "profiles" {
            if profiles.is_some() {
                return Err(invalid());
            }
            let mut list: Vec<crate::settings::Profile> =
                serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            if list.len() > MAX_PEOPLE {
                return Err(invalid());
            }
            let mut ids = BTreeSet::new();
            let mut names = BTreeSet::new();
            for profile in &mut list {
                profile.name = profile.name.trim().into();
                profile.normalize_wake_words();
                if !identifier(&profile.id)
                    || profile.name.is_empty()
                    || profile.name.chars().count() > 40
                    || !ids.insert(profile.id.clone())
                    || !names.insert(profile.name.to_lowercase())
                {
                    return Err(invalid());
                }
            }
            for profile in &mut list {
                if profile.fallback == profile.id
                    || (!profile.fallback.is_empty() && !ids.contains(&profile.fallback))
                {
                    profile.fallback.clear();
                }
            }
            profiles = Some(list);
            continue;
        }
        let (kind, path) = key.split_once('/').ok_or_else(invalid)?;
        let (id, suffix) = path
            .split_once('/')
            .map_or((path, None), |(id, part)| (id, Some(part)));
        if !identifier(id) {
            return Err(invalid());
        }
        let entry = people.entry(id.into()).or_default();
        match (kind, suffix) {
            ("person", None) => {
                let p: Person = serde_json::from_value(value.clone())?;
                if !valid_name(&p.name)
                    || p.name.trim() != p.name
                    || (!p.profile_id.is_empty() && !identifier(&p.profile_id))
                {
                    return Err(invalid());
                }
                entry.person = Some(p);
            }
            ("voice", Some(sample)) if voices && identifier(sample) => {
                let s: ArchivedSample = serde_json::from_value(value.clone())?;
                if s.id != sample
                    || (!s.model.is_empty() && !identifier(&s.model))
                    || !(1..=MAX_DIM).contains(&s.emb.len())
                    || !s.emb.iter().all(|v| v.is_finite())
                    || !s.emb.iter().any(|v| *v != 0.0)
                {
                    return Err(invalid());
                }
                let group = entry.models.entry(s.model.clone()).or_default();
                if group.len() >= MAX_SAMPLES {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                if group
                    .first()
                    .is_some_and(|old| old.emb.len() != s.emb.len())
                {
                    return Err(invalid());
                }
                group.push(s);
                if entry.models.len() > MAX_MODELS {
                    return Err(invalid());
                }
            }
            ("fact", Some(hash)) if facts => {
                let line = value.as_str().ok_or_else(invalid)?;
                if line.is_empty()
                    || line.contains(['\n', '\r'])
                    || profile_lines(line) != line
                    || fingerprint(line.as_bytes()) != hash
                {
                    return Err(invalid());
                }
                entry.facts.insert(hash.into(), line.into());
            }
            _ => return Err(invalid()),
        }
        if people.len() > MAX_PEOPLE {
            return Err(invalid());
        }
    }
    if people.values().any(|v| v.person.is_none()) {
        return Err(invalid());
    }
    let profiles = profiles.ok_or_else(invalid)?;
    let profile_ids: BTreeSet<_> = profiles.iter().map(|p| p.id.as_str()).collect();
    if people.values().any(|entry| {
        entry.person.as_ref().is_some_and(|person| {
            !person.profile_id.is_empty() && !profile_ids.contains(person.profile_id.as_str())
        })
    }) {
        return Err(invalid());
    }
    Ok((people, profiles))
}

// Два одноимённых человека с разных колонок остаются отдельными людьми. Для второго
// добавляем короткую буквенную метку, допустимую и для ручного переименования.
fn unique_name(name: String, names: &mut BTreeSet<String>) -> String {
    if names.insert(name.to_lowercase()) {
        return name;
    }
    let base = name.chars().take(37).collect::<String>();
    for n in 0..=MAX_PEOPLE {
        let candidate = format!(
            "{}-{}{}",
            base.trim_end(),
            (b'A' + (n / 26) as u8) as char,
            (b'A' + (n % 26) as u8) as char
        );
        if names.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!("число людей проверено до выбора имени")
}

fn replace_samples(p: &mut Voiceprint, mut models: BTreeMap<String, Vec<ArchivedSample>>) {
    if !models.contains_key(&p.model) {
        p.model = models.keys().next().cloned().unwrap_or_default();
    }
    let mut active = models.remove(&p.model).unwrap_or_default();
    active.sort_by_key(|s| {
        p.sample_ids
            .iter()
            .position(|id| id == &s.id)
            .unwrap_or(MAX_SAMPLES)
    });
    (p.sample_ids, p.embeddings) = active.into_iter().map(|s| (s.id, s.emb)).unzip();
    p.archive = Some(models.into_values().flatten().collect());
}

struct Edit {
    memory: Arc<Memory>,
    old: String,
    new: String,
}

fn update_with_profiles(
    bio: &BioStore,
    root: Option<&Arc<Memory>>,
    profiles: &mut Vec<crate::settings::Profile>,
    voices: bool,
    before: &Rows,
    next: &Rows,
) -> io::Result<()> {
    let current = bio.snapshot();
    if &snapshot_with_profiles(&current, profiles, voices, root)? != before {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let (mut incoming, incoming_profiles) = parse(next, voices, root.is_some())?;
    let mut people = Vec::new();
    let mut edits = Vec::new();
    for p in &current {
        if p.local_only {
            if incoming.contains_key(&p.id) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            people.push(p.clone());
        } else if !incoming.contains_key(&p.id) {
            // Сосед не вправе удалить слепки, оставленные вне синхронизации.
            if !voices && p.has_samples() {
                people.push(Voiceprint {
                    local_only: true,
                    ..p.clone()
                });
            }
            if root.is_some() {
                incoming.insert(p.id.clone(), Incoming::default());
            }
        }
    }
    if people.len() + incoming.values().filter(|v| v.person.is_some()).count() > MAX_PEOPLE {
        return Err(invalid());
    }
    let mut names = people.iter().map(|p| p.name.to_lowercase()).collect();
    for (id, data) in incoming {
        if let Some(meta) = data.person {
            let mut p = current
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .unwrap_or_default();
            p.id.clone_from(&id);
            p.name = unique_name(meta.name, &mut names);
            // voice_profile_target проверяет существование ID локально. Не привязываем
            // человека к одноимённому ассистенту с другим ID.
            p.profile_id = meta.profile_id;
            p.disabled = meta.disabled;
            p.memory = meta.memory;
            p.auto_assistant = meta.auto_assistant;
            if voices {
                if data
                    .models
                    .get(&p.model)
                    .and_then(|samples| samples.first())
                    .is_some_and(|sample| {
                        p.embeddings
                            .first()
                            .is_some_and(|old| old.len() != sample.emb.len())
                    })
                {
                    return Err(invalid());
                }
                replace_samples(&mut p, data.models);
            }
            people.push(p);
        }
        if let Some(root) = root {
            let memory = dossier(root, &id);
            let old = memory.facts();
            let prefix = format!("fact/{id}/");
            let old_keys: BTreeSet<_> = old
                .lines()
                .map(|line| format!("{prefix}{}", fingerprint(line.as_bytes())))
                .collect();
            if old_keys.iter().any(|key| !before.contains_key(key))
                || before.keys().filter(|key| key.starts_with(&prefix)).count() != old_keys.len()
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let new = ordered(&old, data.facts);
            if new != old {
                edits.push(Edit { memory, old, new });
            }
        }
    }
    people.sort_by_key(|p| {
        current
            .iter()
            .position(|old| old.id == p.id)
            .unwrap_or(current.len())
    });
    // Сначала проверяем весь пакет. Откат меняет только те досье, которые
    // пользователь или суммаризатор ещё не успел изменить после этой записи.
    let mut written = 0;
    let result = (|| {
        for edit in &edits {
            edit.memory
                .copy_profile(Some(&edit.old), &edit.new)
                .map_err(|_| invalid())?;
            written += 1;
        }
        bio.replace_if_current(&current, people)?;
        *profiles = incoming_profiles;
        Ok(())
    })();
    if result.is_err() {
        for edit in edits[..written].iter().rev() {
            if edit
                .memory
                .copy_profile(Some(&edit.new), &edit.old)
                .is_err()
            {
                log::warn!("Люди: не удалось откатить изменённое досье после прерванного обмена");
            }
        }
    }
    result
}

fn update(
    bio: &BioStore,
    root: Option<&Arc<Memory>>,
    voices: bool,
    before: &Rows,
    next: &Rows,
) -> io::Result<()> {
    update_with_profiles(bio, root, &mut Vec::new(), voices, before, next)
}

pub(super) fn apply(
    app: &App,
    voices: bool,
    facts: bool,
    before: &Rows,
    next: &Rows,
) -> io::Result<()> {
    let root = memory(app, facts)?;
    app.store.update(|settings| -> io::Result<()> {
        update_with_profiles(&app.bio, root, &mut settings.profiles, voices, before, next)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bio::BioAnalysis, settings::rand_hex};

    fn person(id: &str) -> Voiceprint {
        Voiceprint {
            id: id.into(),
            name: "Анна".into(),
            profile_id: String::new(),
            model: "model-a".into(),
            sample_ids: vec!["a".into()],
            embeddings: vec![vec![1.0, 0.0]],
            auto_assistant: true,
            ..Default::default()
        }
    }

    fn empty_rows() -> Rows {
        BTreeMap::from([("profiles".into(), serde_json::json!([]))])
    }

    #[test]
    fn people_roundtrip_preserves_personal_facts_and_deletes_only_shared_data() {
        let dir = std::env::temp_dir().join(format!("people-{}", rand_hex(8)));
        std::fs::create_dir_all(&dir).unwrap();
        let open = || {
            Memory::load(
                dir.join("memory.json"),
                Box::new(|| true),
                Box::new(jiff::Zoned::now),
            )
        };
        let bio = BioStore::open(&dir);
        let root = open();
        let mut assistant = crate::settings::Profile::default();
        assistant.id = "p123".into();
        assistant.name = "Домашний".into();
        let source_profiles = vec![assistant];
        let mut person = person("a1");
        person.profile_id = "p123".into();
        let mut rows = snapshot_with_profiles(&[person], &source_profiles, true, None).unwrap();
        let mut profiles = Vec::new();
        let line = "- Любит чай";
        rows.insert(
            format!("fact/a1/{}", fingerprint(line.as_bytes())),
            Value::from(line),
        );
        update_with_profiles(&bio, Some(&root), &mut profiles, true, &empty_rows(), &rows).unwrap();
        let bio = BioStore::open(&dir);
        let root = open();
        assert_eq!(
            snapshot_with_profiles(&bio.snapshot(), &profiles, true, Some(&root)).unwrap(),
            rows
        );
        let heard = BioAnalysis {
            model: "model-a".into(),
            emb: vec![1.0, 0.0],
            ..Default::default()
        };
        let matched = bio.hear(&heard, 0.8).0.unwrap();
        assert!(matched.confident && matched.auto_assistant && matched.memory);
        assert_eq!(matched.profile_id, "p123");
        assert!(root.facts().is_empty());
        let local = dossier(&root, "a1");
        local.set_summary("Местный конспект").unwrap();
        let filtered = snapshot(&bio.snapshot(), false, None).unwrap();
        assert_eq!(filtered.len(), 2);
        update(&bio, None, false, &filtered, &empty_rows()).unwrap();
        assert_eq!(
            snapshot(&bio.snapshot(), true, Some(&root)).unwrap(),
            empty_rows()
        );
        assert!(bio.has_prints());
        assert_eq!(local.facts(), line);
        assert_eq!(local.state()["summary"], "Местный конспект");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn linked_assistant_profile_settings_follow_the_person() {
        let dir = std::env::temp_dir().join(format!("people-profile-{}", rand_hex(8)));
        let bio = BioStore::open(&dir);
        let mut profile = crate::settings::Profile::default();
        profile.id = "p123".into();
        profile.name = "Домашний".into();
        profile.voice = "Kore".into();
        profile.prompt = "Говори коротко и спокойно".into();
        let mut person = person("a1");
        person.profile_id = profile.id.clone();
        let rows = snapshot_with_profiles(&[person], &[profile.clone()], true, None).unwrap();
        let mut received = Vec::new();
        update_with_profiles(&bio, None, &mut received, true, &empty_rows(), &rows).unwrap();
        assert_eq!(
            serde_json::to_value(&received[0]).unwrap(),
            serde_json::to_value(profile).unwrap()
        );
        assert_eq!(
            snapshot_with_profiles(&bio.snapshot(), &received, true, None).unwrap(),
            rows
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn same_name_different_ids_and_concurrent_edit() {
        let dir = std::env::temp_dir().join(format!("people-{}", rand_hex(8)));
        let bio = BioStore::open(&dir);
        let rows = snapshot(&[person("2"), person("1")], false, None).unwrap();
        update(&bio, None, false, &empty_rows(), &rows).unwrap();
        let people = bio.snapshot();
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].name, "Анна");
        assert_ne!(people[0].name, people[1].name);
        assert!(!bio.has_prints());
        let before = snapshot(&people, false, None).unwrap();
        bio.rename("1", "Аня").unwrap();
        assert_eq!(
            update(&bio, None, false, &before, &empty_rows())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(bio.snapshot()[0].name, "Аня");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn editing_without_voices_preserves_other_models_after_removing_last_active_sample() {
        let dir = std::env::temp_dir().join(format!("people-{}", rand_hex(8)));
        let bio = BioStore::open(&dir);
        let mut p = person("a1");
        p.archive = Some(vec![ArchivedSample {
            id: "b".into(),
            model: "model-b".into(),
            emb: vec![0.0, 1.0],
        }]);
        let rows = snapshot(&[p], true, None).unwrap();
        update(&bio, None, true, &empty_rows(), &rows).unwrap();
        let before = snapshot(&bio.snapshot(), false, None).unwrap();
        let mut changed = before.clone();
        changed.get_mut("person/a1").unwrap()["name"] = Value::from("Аня");
        update(&bio, None, false, &before, &changed).unwrap();
        bio.remove_sample("a1", "a").unwrap();
        let people = BioStore::open(&dir).snapshot();
        assert_eq!(snapshot(&people, false, None).unwrap(), changed);
        let all = snapshot(&people, true, None).unwrap();
        assert!(!all.contains_key("voice/a1/a"));
        assert_eq!(all["voice/a1/b"], rows["voice/a1/b"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_dimension_mismatch_for_the_same_voice_model() {
        let dir = std::env::temp_dir().join(format!("people-model-{}", rand_hex(8)));
        let bio = BioStore::open(&dir);
        let mut current = person("a1");
        current.embeddings = vec![vec![1.0, 0.0, 0.0]];
        let before = snapshot(&[current], true, None).unwrap();
        update(&bio, None, true, &empty_rows(), &before).unwrap();
        let mut incoming = before.clone();
        incoming.get_mut("voice/a1/a").unwrap()["emb"] = serde_json::json!([1.0, 0.0]);
        assert!(update(&bio, None, true, &before, &incoming).is_err());
        assert_eq!(snapshot(&bio.snapshot(), true, None).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reject_unrequested_or_invalid_rows_without_writing() {
        let mut rows = snapshot(&[person("a1")], true, None).unwrap();
        assert!(parse(&rows, false, true).is_err());
        rows.insert("fact/a1/wrong".into(), Value::from("- факт"));
        assert!(parse(&rows, true, true).is_err());
        rows.remove("fact/a1/wrong");
        for i in 1..=MAX_SAMPLES {
            let sample = ArchivedSample {
                id: i.to_string(),
                model: "model-a".into(),
                emb: vec![0.0, 1.0],
            };
            rows.insert(
                format!("voice/a1/{i}"),
                serde_json::to_value(sample).unwrap(),
            );
        }
        assert!(
            matches!(parse(&rows, true, false), Err(e) if e.kind() == io::ErrorKind::AlreadyExists)
        );
        rows.get_mut("voice/a1/a").unwrap()["model"] = Value::from("model-b");
        assert!(parse(&rows, true, false).is_ok());
        rows.get_mut("voice/a1/a").unwrap()["emb"] = serde_json::json!([]);
        assert!(parse(&rows, true, false).is_err());
    }
}
