//! Read- and write-normalisation, driven by one declarative table per format.
//!
//! * **Read**: for every field the table lists raw keys in priority order; the first
//!   key that has a value wins. A different value in a lower-priority key is
//!   shadowed, never deleted.
//! * **Write**: every field has exactly one canonical key, and it is always the
//!   first (highest-priority) read key. That invariant is what makes it safe to
//!   leave other keys alone: a value we write can never be hidden by an older one.
//!
//! Backends translate between their container structures and the neutral
//! `Raw` map (`key -> values`); they know nothing about priorities.
//! Supporting another field or format means adding table rows, not code paths.

use std::collections::BTreeMap;

use super::model::{Field, Metadata};

/// Neutral view of a file's tags: key -> values, in file order.
pub type Raw = BTreeMap<String, Vec<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// One string.
    Text,
    /// One key holding several values (repeated entries / array items).
    List,
    /// One string holding comma-separated values (Matroska `KEYWORDS`).
    CommaList,
}

#[derive(Debug)]
pub struct Rule {
    pub field: Field,
    /// Raw keys, highest priority first. `read[0]` is the canonical write key.
    pub read: &'static [&'static str],
    pub codec: Codec,
}

#[derive(Debug)]
pub struct Schema {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only read by `check`, which is test-only")
    )]
    pub name: &'static str,
    pub rules: &'static [Rule],
}

impl Schema {
    pub fn rule(&self, field: Field) -> Option<&Rule> {
        self.rules.iter().find(|r| r.field == field)
    }

    pub fn canonical(&self, field: Field) -> Option<&'static str> {
        self.rule(field).and_then(|r| r.read.first().copied())
    }

    /// Every canonical key — used by backends to know what they own.
    #[cfg(test)]
    pub fn canonical_keys(&self) -> Vec<&'static str> {
        self.rules
            .iter()
            .filter_map(|r| r.read.first().copied())
            .collect()
    }

    /// Invariant checked by tests: each field appears once and has a key.
    #[cfg(test)]
    pub fn check(&self) -> Result<(), String> {
        for f in Field::ALL {
            let n = self.rules.iter().filter(|r| r.field == f).count();
            if n != 1 {
                return Err(format!("{}: field {f:?} has {n} rules", self.name));
            }
        }
        if self.rules.iter().any(|r| r.read.is_empty()) {
            return Err(format!("{}: a rule has no keys", self.name));
        }
        Ok(())
    }
}

/// Result of reading: the normalised metadata plus where each value came from.
pub struct Normalised {
    pub metadata: Metadata,
    pub provenance: BTreeMap<Field, String>,
}

pub fn read(schema: &Schema, raw: &Raw) -> Normalised {
    let mut md = Metadata::default();
    let mut provenance = BTreeMap::new();
    for rule in schema.rules {
        for key in rule.read {
            let Some(values) = raw.get(*key) else {
                continue;
            };
            let values: Vec<String> = values
                .iter()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect();
            if values.is_empty() {
                continue;
            }
            let values = match rule.codec {
                Codec::CommaList => values
                    .iter()
                    .flat_map(|v| v.split(','))
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect(),
                // Taggers that can't write repeated entries put several
                // names in one, `A; B` (ffmpeg, Windows' XP* fields).
                Codec::List => values
                    .iter()
                    .flat_map(|v| v.split(';'))
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect(),
                Codec::Text => values,
            };
            apply(&mut md, rule.field, rule.codec, values);
            provenance.insert(rule.field, (*key).to_owned());
            break;
        }
    }
    Normalised {
        metadata: md,
        provenance,
    }
}

fn apply(md: &mut Metadata, field: Field, codec: Codec, values: Vec<String>) {
    let first = values.first().cloned();
    match field {
        Field::Title => md.title = first,
        Field::Description => md.description = first,
        Field::Date => md.date = first,
        Field::Source => md.source = first,
        Field::Performers => md.performers = values,
        Field::Tags => md.tags = values,
    }
    let _ = codec;
}

/// One change to apply to the canonical key of a field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawWrite {
    pub field: Field,
    pub key: &'static str,
    /// `None` removes the key (the field was cleared).
    pub values: Option<Vec<String>>,
    /// Lower-priority keys to remove as well. Only set when the field is cleared:
    /// otherwise a fallback key would shine through and the field could never be
    /// emptied. Plain edits never touch these.
    pub also_remove: &'static [&'static str],
}

/// Turns a validated `Metadata` into canonical-key writes. Only fields whose
/// normalised value differs from `current` produce a write, so untouched
/// metadata is never rewritten (or reformatted).
pub fn plan_writes(schema: &Schema, current: &Metadata, wanted: &Metadata) -> Vec<RawWrite> {
    let mut out = Vec::new();
    for rule in schema.rules {
        let Some(key) = rule.read.first().copied() else {
            continue;
        };
        let (old, new) = (project(current, rule.field), project(wanted, rule.field));
        if old == new {
            continue;
        }
        let clearing = new.is_empty();
        let values = if clearing {
            None
        } else {
            Some(match rule.codec {
                Codec::CommaList => vec![new.join(",")],
                Codec::Text => vec![new.join("\n")],
                Codec::List => new,
            })
        };
        out.push(RawWrite {
            field: rule.field,
            key,
            values,
            also_remove: if clearing { &rule.read[1..] } else { &[] },
        });
    }
    out
}

/// A field as a list of strings, for comparing and encoding.
fn project(md: &Metadata, field: Field) -> Vec<String> {
    let one = |o: &Option<String>| o.iter().cloned().collect::<Vec<_>>();
    match field {
        Field::Title => one(&md.title),
        Field::Description => one(&md.description),
        Field::Date => one(&md.date),
        Field::Source => one(&md.source),
        Field::Performers => md.performers.clone(),
        Field::Tags => md.tags.clone(),
    }
}

/// The values a field would read back as after `plan_writes` — used by the
/// write-verification step.
pub fn expect_after(schema: &Schema, current: &Metadata, wanted: &Metadata) -> Metadata {
    let mut m = current.clone();
    for w in plan_writes(schema, current, wanted) {
        match w.field {
            Field::Title => m.title = wanted.title.clone(),
            Field::Description => m.description = wanted.description.clone(),
            Field::Date => m.date = wanted.date.clone(),
            Field::Source => m.source = wanted.source.clone(),
            Field::Performers => m.performers = wanted.performers.clone(),
            Field::Tags => m.tags = wanted.tags.clone(),
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Schema = Schema {
        name: "test",
        rules: &[
            Rule {
                field: Field::Title,
                read: &["T", "OLD_T"],
                codec: Codec::Text,
            },
            Rule {
                field: Field::Performers,
                read: &["P", "A"],
                codec: Codec::List,
            },
            Rule {
                field: Field::Date,
                read: &["D"],
                codec: Codec::Text,
            },
            Rule {
                field: Field::Tags,
                read: &["K", "G"],
                codec: Codec::CommaList,
            },
            Rule {
                field: Field::Description,
                read: &["DESC", "COMMENT"],
                codec: Codec::Text,
            },
            Rule {
                field: Field::Source,
                read: &["U"],
                codec: Codec::Text,
            },
        ],
    };

    fn raw(items: &[(&str, &[&str])]) -> Raw {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    #[test]
    fn schema_is_consistent() {
        S.check().unwrap();
    }

    #[test]
    fn first_key_with_a_value_wins_and_fallback_is_used() {
        let r = raw(&[
            ("COMMENT", &["fallback"]),
            ("OLD_T", &["old"]),
            ("T", &["  "]),
        ]);
        let n = read(&S, &r);
        assert_eq!(n.metadata.description.as_deref(), Some("fallback"));
        assert_eq!(n.provenance[&Field::Description], "COMMENT");
        assert_eq!(
            n.metadata.title.as_deref(),
            Some("old"),
            "blank T is skipped"
        );
    }

    #[test]
    fn semicolon_joined_list_entries_split() {
        let n = read(&S, &raw(&[("P", &["Ann; Bo ;", "Cy"])]));
        assert_eq!(n.metadata.performers, ["Ann", "Bo", "Cy"]);
        // Read back unchanged, nothing is rewritten.
        let same = n.metadata.clone();
        assert!(plan_writes(&S, &n.metadata, &same).is_empty());
    }

    #[test]
    fn comma_lists_split() {
        let n = read(&S, &raw(&[("K", &["a, b ,c"])]));
        assert_eq!(n.metadata.tags, ["a", "b", "c"]);
    }

    #[test]
    fn writes_target_the_canonical_key_only_and_only_for_changes() {
        let cur = read(&S, &raw(&[("COMMENT", &["x"]), ("P", &["Ann"])])).metadata;
        let mut want = cur.clone();
        want.description = Some("new".into());
        want.tags = vec!["a".into(), "b".into()];
        let w = plan_writes(&S, &cur, &want);
        assert_eq!(w.len(), 2);
        assert!(
            w.iter()
                .any(|w| w.key == "DESC" && w.values == Some(vec!["new".into()]))
        );
        assert!(
            w.iter()
                .any(|w| w.key == "K" && w.values == Some(vec!["a,b".into()]))
        );
    }

    #[test]
    fn clearing_a_field_removes_its_canonical_key() {
        let cur = read(&S, &raw(&[("U", &["https://x.y"])])).metadata;
        let mut want = cur.clone();
        want.source = None;
        let w = plan_writes(&S, &cur, &want);
        assert_eq!(
            w,
            [RawWrite {
                field: Field::Source,
                key: "U",
                values: None,
                also_remove: &[]
            }]
        );
    }
}
