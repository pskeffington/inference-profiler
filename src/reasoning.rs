#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasoningTags {
    pub open: String,
    pub close: String,
    pub starts_open: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeparatedText {
    pub visible: String,
    pub reasoning: String,
    pub reclassify_visible: bool,
}

#[derive(Debug)]
pub struct ReasoningSeparator {
    tags: ReasoningTags,
    inside: bool,
    pending: String,
}

impl ReasoningSeparator {
    pub fn new(tags: ReasoningTags) -> Self {
        ReasoningSeparator {
            inside: tags.starts_open,
            tags,
            pending: String::new(),
        }
    }

    pub fn push(&mut self, fragment: &str) -> SeparatedText {
        self.pending.push_str(fragment);
        let mut separated = SeparatedText::default();
        loop {
            let open = self.pending.find(self.tags.open.as_str());
            let close = self.pending.find(self.tags.close.as_str());
            let boundary = match (self.inside, open, close) {
                (true, _, Some(position)) => Some((position, self.tags.close.len(), true)),
                (true, _, None) => None,
                (false, Some(start), Some(end)) if end < start => {
                    Some((end, self.tags.close.len(), true))
                }
                (false, Some(position), _) => Some((position, self.tags.open.len(), false)),
                (false, None, Some(position)) => Some((position, self.tags.close.len(), true)),
                (false, None, None) => None,
            };
            let Some((position, length, closes)) = boundary else {
                let held = self.held_suffix_length();
                let released = self.pending.len() - held;
                let ready = self.pending[..released].to_string();
                self.pending = self.pending[released..].to_string();
                self.assign(&mut separated, &ready);
                return separated;
            };
            let before = self.pending[..position].to_string();
            self.pending = self.pending[position + length..].to_string();
            if closes && !self.inside {
                self.inside = true;
                separated.reclassify_visible = true;
                let misplaced = std::mem::take(&mut separated.visible);
                separated.reasoning.push_str(&misplaced);
            }
            self.assign(&mut separated, &before);
            self.inside = !closes;
        }
    }

    pub fn finish(&mut self) -> SeparatedText {
        let mut separated = SeparatedText::default();
        let remainder = std::mem::take(&mut self.pending);
        self.assign(&mut separated, &remainder);
        separated
    }

    fn assign(&self, separated: &mut SeparatedText, text: &str) {
        if self.inside {
            separated.reasoning.push_str(text);
        } else {
            separated.visible.push_str(text);
        }
    }

    fn held_suffix_length(&self) -> usize {
        let open = partial_tag_length(&self.pending, &self.tags.open);
        let close = partial_tag_length(&self.pending, &self.tags.close);
        if self.inside {
            close
        } else {
            open.max(close)
        }
    }
}

fn partial_tag_length(text: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .filter(|length| tag.is_char_boundary(*length))
        .find(|length| text.ends_with(&tag[..*length]))
        .unwrap_or(0)
}
