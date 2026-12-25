//! Minimal DAAP/DMAP TLV encode + decode.
//!
//! element = 4-byte ASCII code + 4-byte big-endian length + payload.
//! Containers nest elements as their payload. The format was validated byte for byte
//! against a live capture.

use std::collections::BTreeSet;

/// Encode one TLV element.
pub fn tlv(code: &str, payload: &[u8]) -> Vec<u8> {
  debug_assert_eq!(code.len(), 4, "DAAP code must be 4 bytes: {code}");
  let mut out = Vec::with_capacity(8 + payload.len());

  out.extend_from_slice(code.as_bytes());
  out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
  out.extend_from_slice(payload);

  out
}

pub fn u8_(code: &str, v: u8) -> Vec<u8> {
  tlv(code, &[v])
}

pub fn u32_(code: &str, v: u32) -> Vec<u8> {
  tlv(code, &v.to_be_bytes())
}

pub fn container(code: &str, children: &[u8]) -> Vec<u8> {
  tlv(code, children)
}

/// A parsed DAAP node: either a leaf (raw bytes) or a container.
#[derive(Debug, Clone)]
pub enum Node {
  Leaf { code: String, bytes: Vec<u8> },
  Container { code: String, children: Vec<Node> },
}

fn known_containers() -> BTreeSet<&'static str> {
  [
    "mebs", "meba", "mebr", "mebp", "mlcl", "mlit", "mida", "ajCA", "ajCE", "ajRA", "mbcl", "ajne",
    "ajns", "ajnr", "ajna", "ajnd", "ajnm", "ajpn",
  ]
  .into_iter()
  .collect()
}

/// Heuristic: does `buf` parse cleanly as a run of 8+ byte TLVs covering it?
fn looks_container(buf: &[u8]) -> bool {
  if buf.len() < 8 {
    return false;
  }

  let mut i = 0usize;
  while i + 8 <= buf.len() {
    if !buf[i..i + 4].iter().all(|b| (0x20..0x7f).contains(b)) {
      return false;
    }

    let ln = u32::from_be_bytes(buf[i + 4..i + 8].try_into().unwrap()) as usize;
    if i + 8 + ln > buf.len() {
      return false;
    }
    i += 8 + ln;
  }

  i == buf.len()
}

/// Parse a DAAP byte stream into nodes.
pub fn parse(buf: &[u8]) -> Vec<Node> {
  let containers = known_containers();
  let mut nodes = Vec::new();

  let mut i = 0usize;
  while i + 8 <= buf.len() {
    let code = String::from_utf8_lossy(&buf[i..i + 4]).into_owned();
    let ln = u32::from_be_bytes(buf[i + 4..i + 8].try_into().unwrap()) as usize;
    let end = (i + 8 + ln).min(buf.len());
    let payload = &buf[i + 8..end];

    if containers.contains(code.as_str()) || (ln >= 8 && looks_container(payload)) {
      nodes.push(Node::Container {
        code,
        children: parse(payload),
      });
    } else {
      nodes.push(Node::Leaf {
        code,
        bytes: payload.to_vec(),
      });
    }
    i = end;
  }
  nodes
}

/// Encode nodes back into the bytes `parse` read them from.
pub fn encode(nodes: &[Node]) -> Vec<u8> {
  nodes
    .iter()
    .flat_map(|n| match n {
      Node::Leaf { code, bytes } => tlv(code, bytes),
      Node::Container { code, children } => container(code, &encode(children)),
    })
    .collect()
}

/// Find the first leaf with `code` anywhere in the tree and read it as a u32.
pub fn find_u32(nodes: &[Node], code: &str) -> Option<u32> {
  for n in nodes {
    match n {
      Node::Leaf { code: c, bytes } if c == code => {
        let mut b = [0u8; 4];
        let take = bytes.len().min(4);
        b[4 - take..].copy_from_slice(&bytes[bytes.len() - take..]);
        return Some(u32::from_be_bytes(b));
      }
      Node::Container { children, .. } => {
        if let Some(v) = find_u32(children, code) {
          return Some(v);
        }
      }
      _ => {}
    }
  }
  None
}

/// Find the first leaf with `code` and read it as a number of up to 8 bytes; 0 if absent.
pub fn find_u64(nodes: &[Node], code: &str) -> u64 {
  let bytes = find_bytes(nodes, code)
    .filter(|b| b.len() <= 8)
    .unwrap_or(&[]);

  bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b))
}

/// Find the first leaf with `code` anywhere in the tree and read it as a UTF-8 string.
pub fn find_str(nodes: &[Node], code: &str) -> Option<String> {
  for n in nodes {
    match n {
      Node::Leaf { code: c, bytes } if c == code => {
        return Some(String::from_utf8_lossy(bytes).into_owned());
      }
      Node::Container { children, .. } => {
        if let Some(v) = find_str(children, code) {
          return Some(v);
        }
      }
      _ => {}
    }
  }
  None
}

/// Find the first leaf with `code` anywhere in the tree and return its raw bytes.
pub fn find_bytes<'a>(nodes: &'a [Node], code: &str) -> Option<&'a [u8]> {
  for n in nodes {
    match n {
      Node::Leaf { code: c, bytes } if c == code => return Some(bytes),
      Node::Container { children, .. } => {
        if let Some(v) = find_bytes(children, code) {
          return Some(v);
        }
      }
      _ => {}
    }
  }
  None
}

/// Collect every container with `code`, returning each one's children.
pub fn collect<'a>(nodes: &'a [Node], code: &str, out: &mut Vec<&'a [Node]>) {
  for n in nodes {
    if let Node::Container { code: c, children } = n {
      if c == code {
        out.push(children);
      }
      collect(children, code, out);
    }
  }
}

/// Every `mstt` (dmap.status) in a reply: the overall one and one per item.
pub fn statuses(nodes: &[Node], out: &mut Vec<u32>) {
  for n in nodes {
    match n {
      Node::Container { children, .. } => statuses(children, out),
      leaf @ Node::Leaf { code, .. } if code == "mstt" => {
        out.extend(find_u32(std::slice::from_ref(leaf), "mstt"))
      }
      _ => {}
    }
  }
}

/// Pretty indented dump (structure only).
pub fn dump(nodes: &[Node], indent: usize, out: &mut String) {
  let pad = "  ".repeat(indent);
  for n in nodes {
    match n {
      Node::Container { code, children } => {
        out.push_str(&format!("{pad}{code} {{\n"));
        dump(children, indent + 1, out);
        out.push_str(&format!("{pad}}}\n"));
      }
      Node::Leaf { code, bytes } => {
        let shown = match std::str::from_utf8(bytes) {
          Ok(s) if s.chars().all(|c| !c.is_control()) => s.to_string(),
          _ => format!("0x{}", hex(bytes)),
        };
        out.push_str(&format!("{pad}{code} [{}] = {shown}\n", bytes.len()));
      }
    }
  }
}

pub fn hex(b: &[u8]) -> String {
  b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample() -> Vec<u8> {
    let item = [
      u32_("miid", 42),
      tlv("minm", "Song".as_bytes()),
      u8_("asrt", 5),
    ]
    .concat();
    let list = container("mlcl", &container("mlit", &item));
    container("mebs", &[u32_("mstt", 200), list].concat())
  }

  #[test]
  fn tlv_writes_code_length_and_payload() {
    assert_eq!(u32_("miid", 1), b"miid\0\0\0\x04\0\0\0\x01");
  }

  #[test]
  fn parse_then_encode_gives_the_same_bytes() {
    let bytes = sample();
    assert_eq!(encode(&parse(&bytes)), bytes);
  }

  #[test]
  fn finds_values_at_any_depth() {
    let nodes = parse(&sample());
    assert_eq!(find_u32(&nodes, "miid"), Some(42));
    assert_eq!(find_u64(&nodes, "miid"), 42);
    assert_eq!(find_str(&nodes, "minm").as_deref(), Some("Song"));
    assert_eq!(find_bytes(&nodes, "asrt"), Some(&[5][..]));
    assert_eq!(find_u32(&nodes, "none"), None);
    assert_eq!(find_u64(&nodes, "none"), 0);
  }

  #[test]
  fn collects_containers_and_statuses() {
    let nodes = parse(&sample());
    let mut items = Vec::new();
    collect(&nodes, "mlit", &mut items);
    assert_eq!(items.len(), 1);

    let mut found = Vec::new();
    statuses(&nodes, &mut found);
    assert_eq!(found, [200]);
  }

  #[test]
  fn parse_survives_truncated_input() {
    let bytes = sample();
    for end in 0..bytes.len() {
      parse(&bytes[..end]);
    }
  }

  #[test]
  fn parse_cuts_an_overlong_length_to_what_is_there() {
    let nodes = parse(b"minm\xff\xff\xff\xffab");
    assert_eq!(find_bytes(&nodes, "minm"), Some(&b"ab"[..]));
  }
}
