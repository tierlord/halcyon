//! Addresses to suggest while writing, taken from the mail itself: people the
//! user has written to, and people who wrote. There is no address book to
//! maintain.

use std::collections::HashMap;

use crate::Result;
use crate::reply::{Recipient, parse_recipient};
use crate::store::Store;
use crate::turn::is_noreply_address;

const DAY: f64 = 86_400.0;
/// Having written to someone says far more than having got mail from them.
const WRITTEN_TO: f64 = 20.0;
const HEARD_FROM: f64 = 1.0;

#[derive(Default)]
struct Known {
    score: f64,
    name: Option<String>,
    /// How much `name` can be trusted: what people call themselves beats
    /// what somebody typed once, newer beats older.
    name_rank: (bool, i64),
}

impl Known {
    fn add(&mut self, weight: f64, name: Option<String>, own_words: bool, date: i64, now: i64) {
        // Half as much after three months, a third after six, …
        let age = ((now - date).max(0) as f64) / DAY;
        self.score += weight / (1.0 + age / 90.0);
        let rank = (own_words, date);
        // A name with an address in it is noise at best and at worst a
        // disguise for another sender.
        let name = name.filter(|n| !n.trim().is_empty() && !n.contains('@'));
        if name.is_some() && (self.name.is_none() || rank > self.name_rank) {
            self.name = name;
            self.name_rank = rank;
        }
    }
}

impl Store {
    /// Known addresses, the likeliest recipients first.
    pub fn known_addresses(&self, limit: usize, now: i64) -> Result<Vec<Recipient>> {
        let mut known: HashMap<String, Known> = HashMap::new();

        let mut stmt = self.conn.prepare(
            "SELECT m.to_addrs, m.cc_addrs, COALESCE(m.date, 0) FROM messages m
             JOIN folders f ON f.id = m.folder_id WHERE f.role = 'sent'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let date: i64 = r.get(2)?;
            for column in 0..2 {
                let raw: String = r.get(column)?;
                let list: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
                for who in list.iter().filter_map(|s| parse_recipient(s)) {
                    known
                        .entry(who.address.to_lowercase())
                        .or_default()
                        .add(WRITTEN_TO, who.name, false, date, now);
                }
            }
        }

        // Newsletters, robots and anything suspicious stay out.
        let mut stmt = self.conn.prepare(
            "SELECT m.from_addr, m.from_name, COALESCE(m.date, 0) FROM messages m
             JOIN folders f ON f.id = m.folder_id
             WHERE COALESCE(f.role, '') NOT IN ('sent', 'drafts', 'junk', 'trash')
               AND m.from_addr IS NOT NULL AND m.list_id IS NULL
               AND m.list_unsubscribe = '[]' AND m.phishing_level = 0",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let address: String = r.get::<_, String>(0)?.to_lowercase();
            if !address.contains('@') || is_noreply_address(&address) {
                continue;
            }
            known
                .entry(address)
                .or_default()
                .add(HEARD_FROM, r.get(1)?, true, r.get(2)?, now);
        }

        let mut list: Vec<(String, Known)> = known.into_iter().collect();
        list.sort_by(|(a, x), (b, y)| y.score.total_cmp(&x.score).then_with(|| a.cmp(b)));
        list.truncate(limit);
        Ok(list
            .into_iter()
            .map(|(address, k)| Recipient {
                name: k.name,
                address,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FolderRole;
    use crate::store::tests::{account, header};

    #[test]
    fn people_written_to_come_first_and_robots_not_at_all() {
        let now = 1_000 * 86_400;
        let mut s = Store::open_in_memory().unwrap();
        let a = s.add_account(&account("max@example.org")).unwrap();
        let folder = |path: &str, role| s.upsert_folder(a.id, path, None, role, true).unwrap().id;
        let inbox = folder("INBOX", Some(FolderRole::Inbox));
        let sent = folder("Sent", Some(FolderRole::Sent));
        let junk = folder("Junk", Some(FolderRole::Junk));

        let from = |uid, address: &str, name: &str| {
            let mut h = header(uid, "x", address, now);
            h.from_name = Some(name.into());
            h
        };
        let mut newsletter = from(4, "news@example.net", "Neues");
        newsletter.list_id = Some("news.example.net".into());
        let inbox_mail = [
            from(1, "Anna@example.net", "Anna Beispiel"),
            from(2, "bernd@example.net", "chef@example.com"),
            from(3, "no-reply@example.net", "Shop"),
            newsletter,
            from(5, "bernd@example.net", ""),
        ];
        s.insert_messages(inbox, &inbox_mail).unwrap();
        s.insert_messages(junk, &[from(1, "spam@example.com", "Gewinn")])
            .unwrap();
        let mut written = header(1, "x", "max@example.org", now - 300 * 86_400);
        written.to = vec!["anna@example.net".into()];
        written.cc = vec!["Carla <carla@example.net>".into()];
        s.insert_messages(sent, &[written]).unwrap();

        let got = s.known_addresses(10, now).unwrap();
        let got: Vec<_> = got
            .iter()
            .map(|r| (r.address.as_str(), r.name.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("anna@example.net", Some("Anna Beispiel")),
                ("carla@example.net", Some("Carla")),
                ("bernd@example.net", None),
            ]
        );
        assert_eq!(s.known_addresses(1, now).unwrap().len(), 1);
    }
}
