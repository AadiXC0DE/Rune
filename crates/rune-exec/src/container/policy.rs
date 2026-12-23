//! The buffer that tells Windows what a container may reach.
//!
//! Its form is a FlatBuffer: tables whose fields are found through a list of
//! offsets, with every offset counted from where it is stored. One small writer
//! covers the few field types the policy has.

/// What a container may reach. Every path is absolute and exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Folders that can be read and changed.
    pub writable: Vec<String>,
    /// Folders and files that can only be read, also inside a writable one.
    pub readable: Vec<String>,
    /// Folders and files that cannot be reached at all.
    pub denied: Vec<String>,
    /// What can be connected to.
    pub network: Network,
}

/// What a container may connect to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Network {
    /// Nothing.
    #[default]
    Closed,
    /// One port of 127.0.0.1, where a proxy listens.
    Proxy(u16),
    /// Everything, this machine's own servers included.
    Open,
}

/// Lets the other end be this machine.
const THIS_MACHINE: (usize, Field<'_>) = (2, Field::Text("MXC-Loopback"));

impl Policy {
    /// Returns the policy as the buffer Windows reads.
    pub fn buffer(&self) -> Vec<u8> {
        let mut root = vec![
            // Version 1.0, two 16-bit numbers.
            (0, Field::Inline([1, 0, 0, 0])),
            (4, Field::List(&self.writable)),
            (5, Field::List(&self.readable)),
            (6, Field::List(&self.denied)),
        ];
        let place;
        match self.network {
            Network::Closed => {}
            Network::Proxy(port) => {
                place = format!("http://127.0.0.1:{port}");
                // Windows takes a proxy only with both of these.
                root.push((1, Field::Text("privateNetworkClientServer,networkLoopback")));
                // With a proxy and no rules of its own, everything but that
                // proxy is refused.
                let proxy = (0, Field::Table(vec![(0, Field::Text(&place))]));
                root.push((7, Field::Table(vec![proxy, THIS_MACHINE])));
            }
            Network::Open => {
                root.push((
                    1,
                    Field::Text("internetClient,privateNetworkClientServer,networkLoopback"),
                ));
                // Outgoing connections: allowed.
                let outgoing = (1, Field::Table(vec![(0, Field::Inline([1, 0, 0, 0]))]));
                root.push((7, Field::Table(vec![outgoing, THIS_MACHINE])));
            }
        }
        let mut out = vec![0; 4];
        out.extend(b"PSEC");
        let table = write_table(&mut out, &root);
        point(&mut out, 0, table);
        out
    }
}

/// One field of a table, stored in four bytes or as an offset to what follows.
enum Field<'a> {
    Inline([u8; 4]),
    Text(&'a str),
    List(&'a [String]),
    Table(Vec<(usize, Field<'a>)>),
}

/// Writes a table with its fields by slot, and returns where it starts.
fn write_table(out: &mut Vec<u8>, fields: &[(usize, Field<'_>)]) -> usize {
    let slots = fields
        .iter()
        .map(|(slot, _)| slot.saturating_add(1))
        .max()
        .unwrap_or(0);
    // The list of offsets: its own size, the table's size, then one per slot.
    let mut offsets = vec![0_u16; slots.saturating_add(2)];
    offsets[0] = short(offsets.len().saturating_mul(2));
    offsets[1] = short(fields.len().saturating_add(1).saturating_mul(4));
    for (index, (slot, _)) in fields.iter().enumerate() {
        offsets[slot.saturating_add(2)] = short(index.saturating_add(1).saturating_mul(4));
    }
    align(out);
    let list = out.len();
    out.extend(offsets.iter().flat_map(|offset| offset.to_le_bytes()));
    align(out);
    let table = out.len();
    out.extend(long(table.saturating_sub(list)));
    let first = out.len();
    out.resize(first.saturating_add(fields.len().saturating_mul(4)), 0);
    for (index, (_, field)) in fields.iter().enumerate() {
        let at = first.saturating_add(index.saturating_mul(4));
        let target = match field {
            Field::Inline(bytes) => {
                out[at..at.saturating_add(4)].copy_from_slice(bytes);
                continue;
            }
            Field::Text(text) => write_text(out, text),
            Field::List(items) => {
                align(out);
                let list = out.len();
                out.extend(long(items.len()));
                let first = out.len();
                out.resize(first.saturating_add(items.len().saturating_mul(4)), 0);
                for (index, item) in items.iter().enumerate() {
                    let text = write_text(out, item);
                    point(out, first.saturating_add(index.saturating_mul(4)), text);
                }
                list
            }
            Field::Table(fields) => write_table(out, fields),
        };
        point(out, at, target);
    }
    table
}

/// Writes a string: its length, its bytes and a NUL.
fn write_text(out: &mut Vec<u8>, text: &str) -> usize {
    align(out);
    let start = out.len();
    out.extend(long(text.len()));
    out.extend(text.as_bytes());
    out.push(0);
    start
}

/// Stores the distance from `at` to `target` at `at`.
fn point(out: &mut [u8], at: usize, target: usize) {
    out[at..at.saturating_add(4)].copy_from_slice(&long(target.saturating_sub(at)));
}

fn align(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

/// Sizes here are bounded by the length of a command line, far below either
/// limit; a value over it gives a buffer Windows refuses.
fn long(value: usize) -> [u8; 4] {
    u32::try_from(value).unwrap_or(u32::MAX).to_le_bytes()
}

fn short(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    fn number(buffer: &[u8], at: usize) -> usize {
        u32::from_le_bytes(buffer[at..at + 4].try_into().expect("four bytes")) as usize
    }

    /// Follows the field in `slot` of the table at `table`, when it is there.
    fn field(buffer: &[u8], table: usize, slot: usize) -> Option<usize> {
        let list = table - number(buffer, table);
        let half =
            |at: usize| u16::from_le_bytes(buffer[at..at + 2].try_into().expect("two")) as usize;
        let at = 4 + slot * 2;
        (at < half(list))
            .then(|| half(list + at))
            .filter(|offset| *offset != 0)
            .map(|offset| table + offset)
    }

    fn follow(buffer: &[u8], at: usize) -> usize {
        at + number(buffer, at)
    }

    fn text(buffer: &[u8], at: usize) -> String {
        assert_eq!(at % 4, 0, "a string starts on four bytes");
        let end = at + 4 + number(buffer, at);
        assert_eq!(buffer[end], 0);
        String::from_utf8(buffer[at + 4..end].to_vec()).expect("text")
    }

    fn list(buffer: &[u8], table: usize, slot: usize) -> Vec<String> {
        let start = follow(buffer, field(buffer, table, slot).expect("list"));
        (0..number(buffer, start))
            .map(|index| text(buffer, follow(buffer, start + 4 + index * 4)))
            .collect()
    }

    #[test]
    fn a_policy_reads_back_from_its_buffer() {
        let mut policy = Policy {
            writable: vec![r"C:\work".to_owned(), r"C:\temp folder".to_owned()],
            readable: vec![r"C:\tools".to_owned()],
            denied: Vec::new(),
            network: Network::Closed,
        };
        let closed = policy.buffer();
        assert_eq!(&closed[4..8], b"PSEC");
        let root = follow(&closed, 0);
        let version = field(&closed, root, 0).expect("version");
        assert_eq!(closed[version..version + 4], [1, 0, 0, 0]);
        assert_eq!(list(&closed, root, 4), policy.writable);
        assert_eq!(list(&closed, root, 5), policy.readable);
        assert_eq!(list(&closed, root, 6), policy.denied);
        // No network means neither the capability nor a network policy.
        assert_eq!(field(&closed, root, 1), None);
        assert_eq!(field(&closed, root, 7), None);

        policy.network = Network::Open;
        let open = policy.buffer();
        let root = follow(&open, 0);
        let capabilities = follow(&open, field(&open, root, 1).expect("capabilities"));
        assert!(text(&open, capabilities).starts_with("internetClient,"));
        let network = follow(&open, field(&open, root, 7).expect("network"));
        let outgoing = follow(&open, field(&open, network, 1).expect("outgoing"));
        assert_eq!(open[field(&open, outgoing, 0).expect("action")], 1);
        let peer = follow(&open, field(&open, network, 2).expect("peer"));
        assert_eq!(text(&open, peer), "MXC-Loopback");
        assert_eq!(list(&open, root, 4), policy.writable);

        policy.network = Network::Proxy(8080);
        let held = policy.buffer();
        let root = follow(&held, 0);
        let capabilities = follow(&held, field(&held, root, 1).expect("capabilities"));
        assert_eq!(
            text(&held, capabilities),
            "privateNetworkClientServer,networkLoopback"
        );
        let network = follow(&held, field(&held, root, 7).expect("network"));
        let proxy = follow(&held, field(&held, network, 0).expect("proxy"));
        let place = follow(&held, field(&held, proxy, 0).expect("address"));
        assert_eq!(text(&held, place), "http://127.0.0.1:8080");
        // Nothing is said about other connections, so none is allowed.
        assert_eq!(field(&held, network, 1), None);
    }
}
