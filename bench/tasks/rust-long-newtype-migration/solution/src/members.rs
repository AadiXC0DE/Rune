use std::collections::BTreeMap;

use crate::ids::MemberId;

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub id: MemberId,
    pub name: String,
    pub max_loans: usize,
}

#[derive(Default)]
pub struct Members {
    by_id: BTreeMap<MemberId, Member>,
    last_id: u32,
}

impl Members {
    pub fn join(&mut self, name: &str, max_loans: usize) -> MemberId {
        self.last_id += 1;
        let id = MemberId(self.last_id);
        self.by_id.insert(id, Member { id, name: name.to_string(), max_loans });
        id
    }

    pub fn get(&self, id: MemberId) -> Option<&Member> {
        self.by_id.get(&id)
    }

    pub fn rename(&mut self, id: MemberId, name: &str) -> bool {
        match self.by_id.get_mut(&id) {
            Some(member) => {
                member.name = name.to_string();
                true
            }
            None => false,
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Member> {
        self.by_id.values()
    }
}
