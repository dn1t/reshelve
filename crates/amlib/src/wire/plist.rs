//! Minimal XML property-list reader/writer, just what SGCourier speaks.
//! The writer reproduces the Windows client's bytes exactly (sorted keys, tab indent, no
//! trailing newline), as checked against captures of that client.

use anyhow::{Result, anyhow, bail};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
  Dict(BTreeMap<String, Value>),
  Array(Vec<Value>),
  Str(String),
  Int(i64),
  Bool(bool),
  /// `<data>`, `<date>` and `<real>`: element name + raw text, kept verbatim.
  Raw(String, String),
}

pub fn dict<const N: usize>(items: [(&str, Value); N]) -> Value {
  Value::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn s(v: impl Into<String>) -> Value {
  Value::Str(v.into())
}

impl Value {
  pub fn get(&self, key: &str) -> Option<&Value> {
    match self {
      Value::Dict(d) => d.get(key),
      _ => None,
    }
  }

  /// Walk nested dict keys.
  pub fn at(&self, path: &[&str]) -> Option<&Value> {
    path.iter().try_fold(self, |v, k| v.get(k))
  }

  pub fn as_str(&self) -> Option<&str> {
    match self {
      Value::Str(v) => Some(v),
      _ => None,
    }
  }

  /// Integers, including the ones SGCourier sends as strings (`"offset": "0"`).
  pub fn as_int(&self) -> Option<i64> {
    match self {
      Value::Int(v) => Some(*v),
      Value::Str(v) => v.trim().parse().ok(),
      _ => None,
    }
  }

  pub fn items(&self) -> &[Value] {
    match self {
      Value::Array(v) => v,
      _ => &[],
    }
  }

  /// The structure without its contents, safe to print: strings and data show only their
  /// length and ids are hidden. Action names, flags and other numbers stay readable.
  pub fn shape(&self) -> String {
    match self {
      Value::Dict(d) => {
        let one = |(k, v): (&String, &Value)| match v {
          Value::Str(t) if k == "action" => format!("{k}={t}"),
          Value::Int(_) if k.to_ascii_lowercase().ends_with("id") => format!("{k}=<id>"),
          v => format!("{k}={}", v.shape()),
        };
        format!("{{{}}}", d.iter().map(one).collect::<Vec<_>>().join(", "))
      }
      Value::Array(a) => format!(
        "[{}]",
        a.iter().map(Value::shape).collect::<Vec<_>>().join(", ")
      ),
      Value::Str(t) => format!("<{} chars>", t.len()),
      Value::Raw(tag, t) => format!("<{tag}, {} chars>", t.len()),
      Value::Int(n) => n.to_string(),
      Value::Bool(b) => b.to_string(),
    }
  }

  pub fn to_xml(&self) -> Vec<u8> {
    let mut out =
      String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n");

    self.write(0, &mut out);
    out.push_str("</plist>");
    out.into_bytes()
  }

  fn write(&self, depth: usize, out: &mut String) {
    let pad = "\t".repeat(depth);

    match self {
      Value::Dict(d) => {
        out.push_str(&format!("{pad}<dict>\n"));
        for (k, v) in d {
          out.push_str(&format!("{pad}\t<key>{}</key>\n", escape(k)));
          v.write(depth + 1, out);
        }
        out.push_str(&format!("{pad}</dict>\n"));
      }
      Value::Array(a) => {
        out.push_str(&format!("{pad}<array>\n"));
        a.iter().for_each(|v| v.write(depth + 1, out));
        out.push_str(&format!("{pad}</array>\n"));
      }
      Value::Str(v) => out.push_str(&format!("{pad}<string>{}</string>\n", escape(v))),
      Value::Int(v) => out.push_str(&format!("{pad}<integer>{v}</integer>\n")),
      Value::Bool(v) => out.push_str(&format!("{pad}<{v}/>\n")),
      Value::Raw(t, v) => out.push_str(&format!("{pad}<{t}>{}</{t}>\n", escape(v))),
    }
  }
}

fn escape(v: &str) -> String {
  v.replace('&', "&amp;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
}

fn unescape(v: &str) -> Result<String> {
  let mut out = String::new();
  let mut rest = v;

  while let Some(i) = rest.find('&') {
    out.push_str(&rest[..i]);

    let end = rest[i..]
      .find(';')
      .ok_or_else(|| anyhow!("bad XML entity"))?
      + i;
    let ent = &rest[i + 1..end];

    out.push(match ent {
      "amp" => '&',
      "lt" => '<',
      "gt" => '>',
      "quot" => '"',
      "apos" => '\'',
      _ => {
        let code = if let Some(h) = ent.strip_prefix("#x") {
          u32::from_str_radix(h, 16).ok()
        } else {
          ent.strip_prefix('#').and_then(|d| d.parse().ok())
        };
        code
          .and_then(char::from_u32)
          .ok_or_else(|| anyhow!("bad XML entity"))?
      }
    });
    rest = &rest[end + 1..];
  }
  out.push_str(rest);
  Ok(out)
}

pub fn parse(bytes: &[u8]) -> Result<Value> {
  let text = std::str::from_utf8(bytes)?;
  let start = text
    .find("<plist")
    .ok_or_else(|| anyhow!("not an XML plist"))?;
  let mut p = Parser {
    rest: &text[start..],
  };
  p.tag()?; // <plist …>
  let t = p.tag()?;
  p.value(t, 0)
}

struct Parser<'a> {
  rest: &'a str,
}

impl<'a> Parser<'a> {
  /// Next tag's contents (without the angle brackets), skipping whitespace.
  fn tag(&mut self) -> Result<&'a str> {
    let r = self.rest.trim_start();
    let r = r
      .strip_prefix('<')
      .ok_or_else(|| anyhow!("plist: expected a tag"))?;
    let end = r.find('>').ok_or_else(|| anyhow!("plist: truncated tag"))?;
    self.rest = &r[end + 1..];
    Ok(&r[..end])
  }

  /// Text up to and including `</name>`.
  fn text(&mut self, name: &str) -> Result<String> {
    let close = format!("</{name}>");
    let end = self
      .rest
      .find(&close)
      .ok_or_else(|| anyhow!("plist: unclosed <{name}>"))?;
    let t = unescape(&self.rest[..end])?;
    self.rest = &self.rest[end + close.len()..];
    Ok(t)
  }

  fn value(&mut self, tag: &str, depth: usize) -> Result<Value> {
    if depth > 32 {
      bail!("plist: nested too deeply");
    }
    Ok(match tag {
      "dict" => {
        let mut d = BTreeMap::new();
        loop {
          match self.tag()? {
            "/dict" => break Value::Dict(d),
            "key" => {
              let k = self.text("key")?;
              let t = self.tag()?;
              d.insert(k, self.value(t, depth + 1)?);
            }
            t => bail!("plist: unexpected <{t}> in dict"),
          }
        }
      }
      "array" => {
        let mut a = Vec::new();
        loop {
          match self.tag()? {
            "/array" => break Value::Array(a),
            t => a.push(self.value(t, depth + 1)?),
          }
        }
      }
      "string" => Value::Str(self.text("string")?),
      "integer" => {
        let t = self.text("integer")?;
        // 64-bit ids can arrive unsigned; keep their bits.
        Value::Int(
          t.trim()
            .parse::<i64>()
            .or_else(|e| t.trim().parse::<u64>().map(|v| v as i64).map_err(|_| e))?,
        )
      }
      "data" | "date" | "real" => Value::Raw(tag.into(), self.text(tag)?),
      "true/" => Value::Bool(true),
      "false/" => Value::Bool(false),
      "dict/" => Value::Dict(BTreeMap::new()),
      "array/" => Value::Array(vec![]),
      "string/" => Value::Str(String::new()),
      t => bail!("plist: unsupported element <{t}>"),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample() -> Value {
    dict([
      ("name", s("A & <B>")),
      ("count", Value::Int(-3)),
      ("done", Value::Bool(true)),
      (
        "jobs",
        Value::Array(vec![dict([("assetId", Value::Int(7))])]),
      ),
      ("blob", Value::Raw("data".into(), "AAAA".into())),
    ])
  }

  #[test]
  fn writes_sorted_keys_with_tabs_and_no_final_newline() {
    let xml = dict([("b", Value::Int(2)), ("a", s("x"))]).to_xml();
    assert_eq!(
      String::from_utf8(xml).unwrap(),
      "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>a</key>\n\t<string>x</string>\n\t<key>b</key>\n\t<integer>2</integer>\n</dict>\n</plist>"
    );
  }

  #[test]
  fn parses_what_it_writes() {
    assert_eq!(parse(&sample().to_xml()).unwrap(), sample());
  }

  #[test]
  fn keeps_the_bits_of_unsigned_ids() {
    let v = parse(b"<plist><integer>18446744073709551615</integer></plist>").unwrap();
    assert_eq!(v, Value::Int(-1));
  }

  #[test]
  fn refuses_broken_and_deeply_nested_input() {
    let deep = format!("<plist>{}", "<array>".repeat(100));
    for bad in ["", "<plist><dict>", "<plist><string>&nope;</string>", &deep] {
      assert!(parse(bad.as_bytes()).is_err(), "{bad}");
    }
  }

  #[test]
  fn shape_hides_contents() {
    let shape = sample().shape();
    assert!(!shape.contains("A &") && !shape.contains("AAAA"));
    assert!(shape.contains("assetId=<id>"));
  }
}
