//! How well a file name or path matches what was typed; lower is better.

pub(super) fn document_score(key: &str, tokens: &[&str]) -> Option<usize> {
    if tokens.is_empty() {
        return None;
    }
    let name = key.rsplit('\\').next().unwrap_or(key);
    tokens.iter().try_fold(0usize, |total, token| {
        match_score(name, token)
            .or_else(|| key.contains(token).then_some(400))
            .map(|score| total.saturating_add(score))
    })
}

fn match_score(name: &str, query: &str) -> Option<usize> {
    if name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(10 + name.chars().count().saturating_sub(query.chars().count()));
    }
    if let Some(position) = name.find(query) {
        let boundary = name[..position]
            .chars()
            .next_back()
            .is_some_and(|letter| !letter.is_alphanumeric());
        return Some(if boundary {
            100 + position
        } else {
            200 + position
        });
    }
    let mut initials = name
        .split(|letter: char| !letter.is_alphanumeric())
        .filter_map(|word| word.chars().next());
    if query.chars().all(|letter| initials.next() == Some(letter)) {
        return Some(150 + query.chars().count() + initials.count());
    }
    let mut letters = query.chars();
    let mut next = letters.next()?;
    let mut first = None;
    for (position, letter) in name.chars().enumerate() {
        if letter == next {
            let start = *first.get_or_insert(position);
            if let Some(letter) = letters.next() {
                next = letter;
            } else {
                let span = position - start;
                return (span <= (query.chars().count() * 2).max(6))
                    .then_some(1_000 + span + start * 2);
            }
        }
    }
    None
}
