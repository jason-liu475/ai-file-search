#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct PathId {
    normalized: Box<str>,
}

impl PathId {
    #[must_use]
    pub fn from_user_path(path: &str) -> Self {
        // Snapshot paths normally need only the final owned copy.
        if !path.contains('\\') && path.split('/').all(|part| !part.is_empty() && part != ".") {
            return Self {
                normalized: path.into(),
            };
        }

        let mut normalized = String::with_capacity(path.len());
        for part in path.split(['/', '\\']) {
            if part.is_empty() || part == "." {
                continue;
            }
            if !normalized.is_empty() {
                normalized.push('/');
            }
            normalized.push_str(part);
        }
        Self {
            normalized: normalized.into_boxed_str(),
        }
    }

    #[must_use]
    pub fn as_normalized(&self) -> &str {
        &self.normalized
    }
}
