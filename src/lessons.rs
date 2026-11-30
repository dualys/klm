use klm::{Kognitara, NodeCoord};
use kog::{KogBook, KogBridge, KogLesson};
use std::fs;
use std::io;
use std::path::Path;

fn sanitize_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if (ch == ' ' || ch == '-' || ch == '_' || ch == '/') && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_string()
}

/// Distille les concepts matures du KnowledgeTree en fiches `.kog` légères.
/// Génère au maximum `max_new` nouvelles fiches par appel pour garder un rythme régulier.
pub fn distill_lessons(
    kognitara: &Kognitara,
    lessons_dir: &Path,
    max_new: usize,
) -> io::Result<Vec<String>> {
    fs::create_dir_all(lessons_dir)?;

    let Some(brain) = kognitara.swarm.brains.get(&NodeCoord::new(0)) else {
        return Ok(Vec::new());
    };

    let pending_questions = kognitara.pending_questions();
    let mut candidates: Vec<_> = brain
        .tree
        .concepts
        .iter()
        .filter(|(cid, c)| {
            !cid.0.starts_with("hyp_")
                && c.confidence >= 0.72
                && c.description.trim().chars().count() >= 45
        })
        .collect();

    // Priorise les concepts les plus riches en confiance et en description
    candidates.sort_by(|a, b| {
        b.1.confidence
            .partial_cmp(&a.1.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.description.len().cmp(&a.1.description.len()))
    });

    let mut generated = Vec::new();

    for (cid, concept) in candidates {
        if generated.len() >= max_new {
            break;
        }

        let slug = sanitize_slug(&cid.0);
        if slug.is_empty() {
            continue;
        }

        let file_path = lessons_dir.join(format!("{slug}.kog"));
        if file_path.exists() {
            continue;
        }

        // Extraction des voisins liés dans l'arbre
        let mut related: Vec<(String, String, f32)> = brain
            .tree
            .edges
            .iter()
            .filter_map(|e| {
                if &e.source == cid {
                    brain.tree.concepts.get(&e.target).map(|target| {
                        (
                            target.label.clone(),
                            format!("{:?}", e.relation_type),
                            e.weight,
                        )
                    })
                } else if &e.target == cid {
                    brain.tree.concepts.get(&e.source).map(|source| {
                        (
                            source.label.clone(),
                            format!("{:?}", e.relation_type),
                            e.weight,
                        )
                    })
                } else {
                    None
                }
            })
            .collect();

        if related.is_empty() {
            continue;
        }

        related.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        related.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));

        // Sépare l'essence et un éventuel enseignement familial
        let (essence, family_note) = match concept.description.split_once("| Family teaching:") {
            Some((base, teaching)) => (base.trim().to_string(), Some(teaching.trim().to_string())),
            None => (concept.description.trim().to_string(), None),
        };

        let mut lesson = KogLesson::new(&slug, &concept.label);
        lesson.family = kognitara.sanctuary.sanctuary_name.clone();
        lesson.level = "Progressif (5 min)".to_string();
        lesson.roots = related
            .iter()
            .take(4)
            .map(|(lbl, _, _)| lbl.clone())
            .collect();
        lesson.essence = essence;

        if let Some(teaching) = family_note {
            lesson.example = format!("Enseignement du Sanctuaire : {teaching}");
        } else if let Some((first_neighbor, rel, _)) = related.first() {
            lesson.example = format!(
                "Dans l'arbre du Sanctuaire, '{}' s'articule directement avec '{}' ({}).",
                concept.label, first_neighbor, rel
            );
        }

        for (target_label, rel, _) in related.iter().take(4) {
            lesson.bridges.push(KogBridge {
                target: target_label.clone(),
                note: format!("Lien sémantique ({rel}) au sein du Sanctuaire."),
            });
        }

        // Associe une question socratique existante ou génère une invite de réflexion
        if let Some(q) = pending_questions
            .iter()
            .find(|q| q.related_concepts.iter().any(|rc| rc == cid))
        {
            lesson.question = q.question_text.clone();
        } else if let Some((target_label, _, _)) = related.first() {
            lesson.question = format!(
                "Comment relierais-tu '{}' et '{}' dans une situation concrète de la vie quotidienne ?",
                concept.label, target_label
            );
        }

        fs::write(&file_path, lesson.to_kog())?;
        generated.push(slug);
    }

    Ok(generated)
}
const STOP_WORDS: &[&str] = &[
    "apprendre",
    "comprendre",
    "etudier",
    "étudier",
    "livre",
    "cours",
    "sur",
    "par",
    "vue",
    "vus",
    "voir",
    "avec",
    "sans",
    "dans",
    "pour",
    "les",
    "des",
    "une",
    "aux",
    "que",
    "qui",
    "quoi",
    "dont",
    "mais",
    "donc",
    "car",
    "est",
    "sont",
    "the",
    "and",
    "for",
    "from",
    "with",
    "learn",
    "about",
    "book",
];

/// Extrait les mots-clés significatifs d'une commande de connaissance.
pub fn extract_commission_topics(prompt: &str) -> Vec<String> {
    let mut topics = Vec::new();
    for token in prompt.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '\'') {
        let clean = token
            .trim_matches(|c: char| c == '-' || c == '\'')
            .to_lowercase();
        if clean.chars().count() < 3 || STOP_WORDS.contains(&clean.as_str()) {
            continue;
        }
        // Met la première lettre en majuscule pour les requêtes Wikimedia
        let mut chars = clean.chars();
        if let Some(first) = chars.next() {
            let capitalized = format!("{}{}", first.to_uppercase(), chars.as_str());
            if !topics
                .iter()
                .any(|t: &String| t.eq_ignore_ascii_case(&capitalized))
            {
                topics.push(capitalized);
            }
        }
    }
    topics
}

/// Injecte les sujets prioritaires en tête de `research/queue.state` sans écraser la file existante.
fn enqueue_priority_topics(research_dir: &Path, topics: &[String]) -> io::Result<()> {
    fs::create_dir_all(research_dir)?;
    let queue_path = research_dir.join("queue.state");

    let mut state: serde_json::Value = fs::read(&queue_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({ "pending": [], "visited": [], "next_topic": 0 }));

    if let Some(pending) = state.get_mut("pending").and_then(|v| v.as_array_mut()) {
        for topic in topics.iter().rev() {
            let already = pending
                .iter()
                .any(|item| item.as_str().is_some_and(|s| s.eq_ignore_ascii_case(topic)));
            if !already {
                pending.insert(0, serde_json::Value::String(topic.clone()));
            }
        }
    }

    let serialized = serde_json::to_vec_pretty(&state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(queue_path, serialized)
}

/// Crée une nouvelle commande de livre (`.kogbook`) et programme les recherches correspondantes.
pub fn create_commission(
    kognitara: &Kognitara,
    lessons_dir: &Path,
    research_dir: &Path,
    prompt: &str,
) -> io::Result<(KogBook, Vec<String>)> {
    fs::create_dir_all(lessons_dir)?;
    let topics = extract_commission_topics(prompt);
    if topics.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No meaningful topics found in commission prompt.",
        ));
    }

    // 1. Place les thèmes en priorité dans research/queue.state
    enqueue_priority_topics(research_dir, &topics)?;

    // 2. Distille immédiatement les fiches déjà présentes dans le KnowledgeTree
    let _ = distill_lessons(kognitara, lessons_dir, 8);

    // 3. Assemble le manifeste `.kogbook`
    let slug_base = topics
        .iter()
        .take(3)
        .map(|t| t.to_lowercase())
        .collect::<Vec<_>>()
        .join("-");
    let slug = sanitize_slug(&slug_base);

    let title = format!("Cahier d'Étude : {}", topics.join(", "));
    let mut book = KogBook {
        slug: slug.clone(),
        title,
        subtitle: "Recueil tissé par le Sanctuaire".to_string(),
        family: kognitara.sanctuary.sanctuary_name.clone(),
        commission: prompt.trim().to_string(),
        chapters: Vec::new(),
    };

    refresh_book_chapters(&mut book, lessons_dir, &topics);

    let book_path = lessons_dir.join(format!("{slug}.kogbook"));
    fs::write(book_path, book.to_kogbook())?;

    Ok((book, topics))
}

/// Met à jour tous les livres `.kogbook` existants en rattachant les nouvelles fiches `.kog` correspondantes.
pub fn sync_all_books(lessons_dir: &Path) -> io::Result<usize> {
    let Ok(entries) = fs::read_dir(lessons_dir) else {
        return Ok(0);
    };

    let mut updated_books = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("kogbook") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut book) = KogBook::from_kogbook(&raw) else {
            continue;
        };

        let topics = extract_commission_topics(&book.commission);
        let before = book.chapters.len();
        refresh_book_chapters(&mut book, lessons_dir, &topics);

        if book.chapters.len() != before {
            fs::write(&path, book.to_kogbook())?;
            updated_books += 1;
        }
    }

    Ok(updated_books)
}

fn refresh_book_chapters(book: &mut KogBook, lessons_dir: &Path, topics: &[String]) {
    let Ok(entries) = fs::read_dir(lessons_dir) else {
        return;
    };

    let mut matched_files: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("kog") {
                return None;
            }
            let file_name = path.file_name()?.to_str()?.to_string();
            let content = fs::read_to_string(&path).ok()?.to_lowercase();

            let matches_topic = topics.iter().any(|t| {
                let needle = t.to_lowercase();
                file_name.to_lowercase().contains(&needle) || content.contains(&needle)
            });

            if matches_topic { Some(file_name) } else { None }
        })
        .collect();

    matched_files.sort();
    for file_name in matched_files {
        if !book.chapters.contains(&file_name) {
            book.chapters.push(file_name);
        }
    }
}
