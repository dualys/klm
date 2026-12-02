use klm::{BrowsingTrace, Kognitara};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::Command;

const ALLOWED_DOMAINS: &[&str] = &[
    "fr.wikipedia.org",
    "fr.wiktionary.org",
    "fr.wikiversity.org",
    "fr.wikibooks.org",
    "fr.wikisource.org",
];

pub(crate) const TOPICS: &[(&str, &str, &str)] = &[
    ("curiosity", "fr.wikipedia.org", "Connaissance"),
    ("wiktionary", "fr.wiktionary.org", "connaissance"),
];

pub(crate) fn topic_enabled(_mind: &Kognitara, _topic: &str, _title: &str) -> bool {
    true
}

fn default_domain() -> String {
    String::from("fr.wikipedia.org")
}

#[derive(Debug, Serialize, Deserialize)]
struct Observation {
    topic: String,
    trace: BrowsingTrace,
}

const MAX_PENDING: usize = 120;
const ARTICLES_PER_CYCLE: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingTopic {
    topic: String,
    #[serde(default = "default_domain")]
    domain: String,
    title: String,
    #[serde(default)]
    failed: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct ResearchQueue {
    pending: VecDeque<PendingTopic>,
    visited: BTreeSet<String>,
    #[serde(default)]
    cycle_step: usize,
}

fn queue_key(domain: &str, title: &str) -> String {
    format!("{}:{}", domain, title.replace('_', " ").to_lowercase())
}

fn title_only_key(title: &str) -> String {
    title.replace('_', " ").to_lowercase()
}

fn public_title(title: &str) -> bool {
    !title.trim().is_empty()
        && title.len() <= 255
        && !title.contains(':')
        && !title.chars().any(char::is_control)
}

fn chronological_noise(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    if t.is_empty() {
        return true;
    }
    if t.starts_with('(')
        || t.strip_prefix('-')
            .unwrap_or(&t)
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        return true;
    }
    let starts_with_day = t
        .split_whitespace()
        .next()
        .is_some_and(|w| w == "1er" || (w.len() <= 2 && w.chars().all(|c| c.is_ascii_digit())));

    let starts_with_year = t
        .split_whitespace()
        .next()
        .is_some_and(|w| w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()));

    starts_with_day || starts_with_year || t.ends_with(" av. j.-c.") || t.starts_with("années ")
}

fn learning_priority(mind: &Kognitara, questions: &[klm::OpenQuestion], title: &str) -> f32 {
    let title = title.replace('_', " ");
    let mut doubt: Option<f32> = None;
    for brain in mind.swarm.brains.values() {
        if let Some(concept) = brain.tree.resolve_exact(&title) {
            if questions
                .iter()
                .any(|question| question.related_concepts.contains(&concept.id))
            {
                return 2.0;
            }
            let value = concept.epistemic_doubt();
            doubt = Some(doubt.map_or(value, |current| current.max(value)));
        }
    }
    doubt.unwrap_or(1.0)
}

fn load_study_topics(directory: &Path) -> Vec<String> {
    let root = directory
        .parent()
        .unwrap_or_else(|| Path::new("/mnt/kognitara"));
    let Ok(bytes) = fs::read(root.join("study_affinities.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    val.get("interests")
        .and_then(|v| v.as_object())
        .map(|map| {
            let mut items: Vec<(String, f64)> = map
                .iter()
                .filter_map(|(k, w)| {
                    let score = w.as_f64().unwrap_or(0.0);
                    (score >= 0.8).then(|| (k.clone(), score))
                })
                .collect();
            items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            items.into_iter().map(|(k, _)| k).collect()
        })
        .unwrap_or_default()
}

fn is_valid_topic(topic: &str) -> bool {
    topic == "curiosity" || topic == "exploration" || topic.starts_with("study:")
}

/// Tire les sujets autonomes directement depuis les questions ouvertes et les concepts
/// incertains du KnowledgeTree (remplace le tableau statique TOPICS).
fn harvest_tree_curiosity_seeds(mind: &Kognitara, limit: usize) -> Vec<String> {
    let mut seeds: Vec<(f32, String)> = Vec::new();

    // 1. Concepts liés aux questions socratiques non résolues
    for q in mind.pending_questions() {
        for cid in &q.related_concepts {
            for brain in mind.swarm.brains.values() {
                if let Some(c) = brain.tree.get_concept(cid) {
                    let lbl = c.label.trim();
                    if public_title(lbl) && !chronological_noise(lbl) && lbl.chars().count() >= 4 {
                        seeds.push((2.0 + q.urgency, lbl.to_string()));
                    }
                }
            }
        }
    }

    // 2. Concepts de l'arbre à fort doute épistémique ou isolés
    if let Some(brain) = mind.swarm.brains.get(&klm::NodeCoord::new(0)) {
        for (cid, concept) in &brain.tree.concepts {
            let lbl = concept.label.trim();
            let id_low = cid.0.to_lowercase();
            if id_low.starts_with("hyp_")
                || id_low.starts_with("concept-")
                || !public_title(lbl)
                || chronological_noise(lbl)
                || lbl.chars().count() < 4
            {
                continue;
            }
            let doubt = concept.epistemic_doubt();
            if doubt >= 0.45 {
                seeds.push((doubt, lbl.to_string()));
            }
        }
    }

    seeds.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::new();
    for (_, label) in seeds {
        if !out.iter().any(|s: &String| s.eq_ignore_ascii_case(&label)) {
            out.push(label);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn classify_child_topic(parent_topic: &str, child_title: &str, study_topics: &[String]) -> String {
    let t = title_only_key(child_title);

    // 1. Correspondance directe avec une étude de la famille
    if let Some(study) = study_topics.iter().find(|s| t.contains(&s.to_lowercase())) {
        return format!("study:{}", study.to_lowercase());
    }

    // 2. Dérive hors-domaine (guerre, régiments, télévision/cinéma) :
    // Kōgnitara ne censure rien et l'apprend librement sous l'étiquette "exploration"
    let drifted_out = t.contains("régiment")
        || t.contains("division ss")
        || t.contains("panzer")
        || t.contains("infanterie")
        || t.contains("bataille de ")
        || t.contains(" à la télévision")
        || t.contains(" au cinéma");

    if drifted_out {
        return String::from("exploration");
    }

    // 3. Si le parent est une étude ("study:..."), vérifie la proximité sémantique
    if let Some(study_name) = parent_topic.strip_prefix("study:") {
        let same_field = t.contains(study_name)
            || study_name
                .split_whitespace()
                .any(|w| w.chars().count() >= 4 && t.contains(w))
            || [
                "musique",
                "baroque",
                "bach",
                "clavecin",
                "orgue",
                "harmonie",
                "contrepoint",
                "fugue",
                "sonate",
                "concerto",
                "cantate",
                "polyphonie",
                "basse",
                "partition",
                "accord",
                "tonalité",
                "compositeur",
                "violon",
                "piano",
                "choral",
                "orchestre",
                "quatuor",
                "symphonie",
            ]
            .iter()
            .any(|kw| t.contains(kw));

        if same_field {
            return parent_topic.to_string();
        } else {
            return String::from("exploration");
        }
    }

    String::from("curiosity")
}

fn select_pending(queue: &ResearchQueue, mind: &Kognitara, step: usize) -> Option<usize> {
    let questions = mind.pending_questions();

    // Voie 1 (pas 0 et 1 sur 3) : Triangulation multi-sites sur les "study:..."
    // Priorise d'abord le Wiktionnaire (définition), puis les cours/livres/sources, puis Wikipédia
    if step < 2 {
        let mut best_study: Option<(usize, f32)> = None;
        for (index, item) in queue.pending.iter().enumerate() {
            if item.failed || !item.topic.starts_with("study:") {
                continue;
            }
            let domain_bonus = match item.domain.as_str() {
                "fr.wiktionary.org" => 0.4,
                "fr.wikiversity.org" | "fr.wikibooks.org" => 0.3,
                "fr.wikisource.org" => 0.25,
                _ => 0.1,
            };
            let priority = learning_priority(mind, &questions, &item.title) + domain_bonus;
            if best_study.is_none_or(|(_, best)| priority > best) {
                best_study = Some((index, priority));
            }
        }
        if let Some((index, _)) = best_study {
            return Some(index);
        }
    }

    // Voie 2 (pas 2, ou repli si la file study est vide) : Curiosité autonome de l'Arbre
    let mut best_auto: Option<(usize, bool, f32)> = None;
    for (index, item) in queue.pending.iter().enumerate() {
        if item.topic.starts_with("study:") {
            continue;
        }
        let priority = learning_priority(mind, &questions, &item.title);
        if best_auto.is_none_or(|(_, failed, best)| {
            (failed && !item.failed) || (!failed && !item.failed && priority > best)
        }) {
            best_auto = Some((index, item.failed, priority));
        }
    }
    if let Some((index, _, _)) = best_auto {
        return Some(index);
    }

    // Repli final : prend n'importe quel élément non échoué restant
    queue
        .pending
        .iter()
        .enumerate()
        .find(|(_, item)| !item.failed)
        .map(|(idx, _)| idx)
}
fn read_queue(directory: &Path) -> Result<Option<ResearchQueue>, String> {
    match fs::read(directory.join("queue.state")) {
        Ok(bytes) => {
            let mut queue: ResearchQueue = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Invalid research queue: {e}"))?;
            queue.pending.retain(|item| {
                public_title(&item.title)
                    && !chronological_noise(&item.title)
                    && is_valid_topic(&item.topic)
                    && ALLOWED_DOMAINS.contains(&item.domain.as_str())
            });
            queue.pending.truncate(MAX_PENDING);
            Ok(Some(queue))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read research queue: {e}")),
    }
}
fn save_queue(directory: &Path, queue: &ResearchQueue) -> Result<(), String> {
    let data = serde_json::to_vec(queue).map_err(|e| format!("Cannot encode queue: {e}"))?;
    atomic_write(&directory.join("queue.state"), &data)
}

fn enqueue(queue: &mut ResearchQueue, topic: &str, domain: &str, title: &str) {
    if !ALLOWED_DOMAINS.contains(&domain) || !public_title(title) || chronological_noise(title) {
        return;
    }
    let key = queue_key(domain, title);
    if queue.pending.len() < MAX_PENDING
        && !queue.visited.contains(&key)
        && !queue
            .pending
            .iter()
            .any(|item| queue_key(&item.domain, &item.title) == key)
    {
        queue.pending.push_back(PendingTopic {
            domain: domain.to_owned(),
            topic: topic.to_owned(),
            title: title.to_owned(),
            failed: false,
        });
    }
}
/// Triangule un sujet sur Wiktionnaire, Wikipédia, Wikiversité, Wikibooks et Wikisource.
fn enqueue_triangulated(
    queue: &mut ResearchQueue,
    topic: &str,
    title: &str,
    full_triangulation: bool,
) {
    let lower = title.trim().to_lowercase();
    let targets: &[(&str, &str)] = if full_triangulation {
        &[
            ("fr.wiktionary.org", &lower),
            ("fr.wikipedia.org", title),
            ("fr.wikiversity.org", title),
            ("fr.wikibooks.org", title),
            ("fr.wikisource.org", title),
        ]
    } else {
        &[("fr.wiktionary.org", &lower), ("fr.wikipedia.org", title)]
    };
    for (domain, target_title) in targets {
        let key = queue_key(domain, target_title);
        if !queue.visited.contains(&key)
            && !queue
                .pending
                .iter()
                .any(|item| queue_key(&item.domain, &item.title) == key)
        {
            if queue.pending.len() >= MAX_PENDING
                && topic.starts_with("study:")
                && let Some(pos) = queue
                    .pending
                    .iter()
                    .rposition(|item| !item.topic.starts_with("study:"))
            {
                queue.pending.remove(pos);
            }
            enqueue(queue, topic, domain, target_title);
        }
    }
}
fn parse_links(body: &[u8]) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Response {
        query: Query,
    }
    #[derive(Deserialize)]
    struct Query {
        pages: Vec<Page>,
    }
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        links: Vec<Link>,
    }
    #[derive(Deserialize)]
    struct Link {
        ns: i32,
        title: String,
    }
    let response: Response =
        serde_json::from_slice(body).map_err(|e| format!("Invalid MediaWiki links: {e}"))?;
    if response.query.pages.len() != 1 {
        return Err("MediaWiki links response must contain one page".into());
    }
    Ok(response
        .query
        .pages
        .into_iter()
        .flat_map(|page| page.links)
        .filter(|link| link.ns == 0 && public_title(&link.title))
        .map(|link| link.title)
        .collect())
}
pub(crate) fn latest_snapshot(path: &Path) -> Result<Kognitara, String> {
    let file = File::open(path).map_err(|e| format!("Cannot open registry: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut latest = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("Cannot read registry: {e}"))?;
        if count == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            std::mem::swap(&mut latest, &mut line);
        }
    }
    if latest.is_empty() {
        return Err("Registry has no complete snapshot.".into());
    }
    let recipe: klm::KpackRecipe =
        serde_json::from_slice(&latest).map_err(|e| format!("Invalid last snapshot: {e}"))?;
    let json = recipe
        .decode()
        .map_err(|e| format!("Cannot decode snapshot: {e}"))?;
    serde_json::from_slice(&json).map_err(|e| format!("Cannot restore snapshot: {e}"))
}
fn parse_summary(domain: &str, topic: &str, body: &[u8]) -> Result<Observation, String> {
    #[derive(Deserialize)]
    struct Response {
        query: Query,
    }
    #[derive(Deserialize)]
    struct Query {
        pages: Vec<Page>,
    }
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        missing: bool,
        #[serde(default)]
        title: String,
        #[serde(default)]
        extract: String,
        #[serde(default)]
        fullurl: String,
        #[serde(default)]
        pageprops: Option<serde_json::Value>,
    }
    if !ALLOWED_DOMAINS.contains(&domain) {
        return Err(format!("Unsupported Wikimedia domain: {domain}"));
    }
    let response: Response =
        serde_json::from_slice(body).map_err(|e| format!("Invalid MediaWiki response: {e}"))?;
    let page = response
        .query
        .pages
        .into_iter()
        .next()
        .ok_or("Empty MediaWiki response")?;
    let is_disambig = page
        .pageprops
        .as_ref()
        .and_then(|p| p.get("disambiguation"))
        .is_some();
    if page.missing
        || is_disambig
        || page.title.trim().is_empty()
        || page.extract.trim().is_empty()
        || !page.fullurl.starts_with(&format!("https://{domain}/wiki/"))
    {
        return Err("Wikimedia returned an unsupported or empty article.".into());
    }
    let excerpt: String = page.extract.chars().take(4000).collect();
    Ok(Observation {
        topic: topic.to_string(),
        trace: BrowsingTrace::new(
            page.fullurl,
            None,
            page.title,
            excerpt,
            vec![topic.to_string(), domain.to_string()],
        ),
    })
}
pub(crate) fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), String> {
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| format!("Cannot create {}: {e}", temp.display()))?;
    let result = (|| -> io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Err(cleanup) = fs::remove_file(&temp) {
            return Err(format!(
                "Cannot write {}: {error}; cleanup failed: {cleanup}",
                path.display()
            ));
        }
        return Err(format!("Cannot write {}: {error}", path.display()));
    }
    Ok(())
}
pub(crate) fn encode_path(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn fetch_summary(domain: &str, title: &str) -> Result<Vec<u8>, String> {
    let url = format!(
        "https://{domain}/w/api.php?action=query&prop=extracts|info|pageprops&exintro=1&explaintext=1&exchars=4000&inprop=url&redirects=1&format=json&formatversion=2&titles={}",
        encode_path(title)
    );
    fetch_url(&url)
}

fn fetch_links(domain: &str, title: &str) -> Result<Vec<String>, String> {
    let url = format!(
        "https://{domain}/w/api.php?action=query&prop=links&plnamespace=0&pllimit=100&format=json&formatversion=2&titles={}",
        encode_path(title)
    );
    parse_links(&fetch_url(&url)?)
}

fn fetch_url(url: &str) -> Result<Vec<u8>, String> {
    let output = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--globoff",
            "--proto",
            "=https",
            "--max-time",
            "30",
            "--connect-timeout",
            "10",
            "--max-filesize",
            "1048576",
            "--user-agent",
            "klm/0.2 (github.com)",
            "--url",
            url,
        ])
        .output()
        .map_err(|e| format!("Cannot start curl: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Wikimedia request failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}
pub fn cycle(registry: &Path, directory: &Path) -> Result<(), String> {
    cycle_with(registry, directory, fetch_summary, fetch_links)
}
pub(crate) fn review_summary(
    mind: &Kognitara,
    topic: &str,
    domain: &str,
    title: &str,
) -> Result<(String, String), String> {
    let observation = parse_summary(domain, topic, &fetch_summary(domain, title)?)?;
    let verdict = mind
        .harvester
        .filter
        .evaluate(&observation.trace.source_url, &observation.trace.snippet);
    if !verdict.is_allowed() {
        return Err(format!("Research source rejected by filter: {verdict:?}"));
    }
    Ok((observation.trace.source_url, observation.trace.snippet))
}
pub(crate) fn worker_lock(directory: &Path) -> Result<File, String> {
    fs::create_dir_all(directory).map_err(|e| format!("Cannot create research directory: {e}"))?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("worker.lock"))
        .map_err(|e| format!("Cannot open research lock: {e}"))?;
    lock.try_lock()
        .map_err(|e| format!("Another research cycle is running: {e}"))?;
    Ok(lock)
}
fn cycle_with(
    registry: &Path,
    directory: &Path,
    fetch: impl Fn(&str, &str) -> Result<Vec<u8>, String>,
    links: impl Fn(&str, &str) -> Result<Vec<String>, String>,
) -> Result<(), String> {
    let _lock = worker_lock(directory)?;
    let mind = latest_snapshot(registry)?;
    let study_topics = load_study_topics(directory);
    let mut queue = read_queue(directory)?.unwrap_or_default();
    let pending_before = queue.pending.len();
    // 1. Triangulation complète (Wiktionnaire, Wikipédia, Wikiversité, Wikibooks, Wikisource)
    // sur chaque sujet d'étude de la famille
    for study_topic in &study_topics {
        let tag = format!("study:{}", study_topic.to_lowercase());
        enqueue_triangulated(&mut queue, &tag, study_topic, true);
    }
    // 2. Curiosité autonome de Kōgnitara tirée de ses questions ouvertes et de ses doutes
    for seed in harvest_tree_curiosity_seeds(&mind, 8) {
        enqueue_triangulated(&mut queue, "curiosity", &seed, false);
    }
    // 3. Filet de sécurité si l'arbre est tout neuf (premier démarrage)
    if queue.pending.is_empty() {
        enqueue_triangulated(&mut queue, "curiosity", "Connaissance", true);
    }
    if queue.pending.len() != pending_before {
        save_queue(directory, &queue)?;
    }
    let mut recorded = 0;
    for attempt in 0..(ARTICLES_PER_CYCLE * 4) {
        if recorded >= ARTICLES_PER_CYCLE {
            break;
        }
        let step = recorded;
        let Some(selected) = select_pending(&queue, &mind, step) else {
            break;
        };
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(800));
        }
        let item = queue.pending[selected].clone();
        let result = (|| {
            let observation = parse_summary(
                &item.domain,
                &item.topic,
                &fetch(&item.domain, &item.title)?,
            )?;
            let verdict = mind
                .harvester
                .filter
                .evaluate(&observation.trace.source_url, &observation.trace.snippet);
            if !verdict.is_allowed() {
                return Err(format!("Research source rejected by filter: {verdict:?}"));
            }
            let hash = blake3::hash(
                format!(
                    "{}\n{}",
                    observation.trace.source_url, observation.trace.snippet
                )
                .as_bytes(),
            );
            let safe_topic_prefix = item.topic.replace(':', "_");
            let path = directory.join(format!("{}-{}.json", safe_topic_prefix, hash.to_hex()));
            if !path.exists() {
                let data = serde_json::to_vec(&observation)
                    .map_err(|e| format!("Cannot encode observation: {e}"))?;
                atomic_write(&path, &data)?;
            }
            let related = links(&item.domain, &item.title)?;
            Ok(related)
        })();
        match result {
            Ok(related) => {
                queue
                    .pending
                    .remove(selected)
                    .ok_or("Selected topic disappeared")?;
                queue.cycle_step = queue.cycle_step.wrapping_add(1);
                queue.visited.insert(queue_key(&item.domain, &item.title));
                for title in related {
                    if chronological_noise(&title) {
                        continue;
                    }
                    let child_topic = classify_child_topic(&item.topic, &title, &study_topics);
                    let limit = if child_topic.starts_with("study:") {
                        45
                    } else {
                        30
                    };
                    if queue
                        .pending
                        .iter()
                        .filter(|pending| pending.topic == child_topic)
                        .count()
                        < limit
                    {
                        // Pour un lien découvert sur Wikipédia, on interroge aussi sa définition Wiktionnaire
                        enqueue(&mut queue, &child_topic, &item.domain, &title);
                        if item.domain == "fr.wikipedia.org" {
                            enqueue(
                                &mut queue,
                                &child_topic,
                                "fr.wiktionary.org",
                                &title.to_lowercase(),
                            );
                        }
                    }
                }
                recorded += 1;
                println!(
                    "Recorded observation for {} ({}) [{}]; {} pending.",
                    item.title,
                    item.domain,
                    item.topic,
                    queue.pending.len()
                );
            }
            Err(error) => {
                let mut failed = queue
                    .pending
                    .remove(selected)
                    .ok_or("Selected topic disappeared")?;
                queue.cycle_step = queue.cycle_step.wrapping_add(1);
                // Sur Wiktionnaire/Wikiversité/Wikibooks, une page absente est normale : on la marque visitée
                if error.contains("404")
                    || error.contains("unsupported or empty article")
                    || failed.domain != "fr.wikipedia.org"
                {
                    queue
                        .visited
                        .insert(queue_key(&failed.domain, &failed.title));
                } else {
                    failed.failed = true;
                    queue.pending.push_back(failed);
                }
                save_queue(directory, &queue)?;
                if recorded == 0 && attempt == (ARTICLES_PER_CYCLE * 4) - 1 {
                    return Err(error);
                }
            }
        }
    }
    save_queue(directory, &queue)?;
    Ok(())
}
pub fn import(mind: &mut Kognitara, directory: &Path) -> Result<usize, String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("Cannot read research journal: {e}")),
    };
    let mut paths: Vec<_> = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("Cannot list research journal: {e}"))?;
    paths.sort();
    let mut count = 0;
    for path in paths {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let id = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Invalid research filename")?
            .to_string();
        if mind.imported_research.contains(&id) {
            continue;
        }
        let data = fs::read(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        let observation: Observation = serde_json::from_slice(&data)
            .map_err(|e| format!("Invalid {}: {e}", path.display()))?;
        if observation.topic.trim().is_empty()
            || !ALLOWED_DOMAINS.iter().any(|d| {
                observation
                    .trace
                    .source_url
                    .starts_with(&format!("https://{d}/wiki/"))
            })
        {
            return Err(format!("Invalid research source in {}", path.display()));
        }
        let report = mind
            .harvest_browsing_trace(&observation.trace)
            .map_err(|e| e.to_string())?;
        if !report.verdict.is_allowed() || report.woven_concepts.is_empty() {
            return Err(format!(
                "Cannot import {}: source rejected or no active brain",
                path.display()
            ));
        }
        mind.imported_research.insert(id);
        count += 1;
    }
    Ok(count)
}
