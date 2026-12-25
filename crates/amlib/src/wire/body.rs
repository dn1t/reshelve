//! Build the ChangeTracks `mebs` edit-command body.
//!
//! Validated byte for byte against a live /edit capture. Confirmed layout:
//!
//! ```text
//! mebs {
//!   mstc = <current UTC time, Unix seconds> (kDMAPCurrentUTCTimeCode)
//!   mlid = 0                         (NOT a session id)
//!   musr = <current server revision> (from the revision pull)
//!   mikd = 0x02                      (dmap.itemkind, 1 byte, 2 = song)
//!   mlcl {
//!     mlit { miid=<u32 id>; <display>=<new>; <sort>=<original> }   (one per track)
//!   }
//! }
//! ```

use super::daap::{container, tlv, u8_, u32_};

/// How the library stores a field.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Form {
  Text,
  /// 16 bits, 0 when empty.
  Number,
  /// 8 bits (`rating_code`).
  Rating,
  /// A number of this many bytes, 0 when empty.
  Int(usize),
  /// A day as 32-bit Unix time, noon UTC; 0 when empty.
  Day,
}

pub struct Field {
  pub name: &'static str,
  pub code: &'static str,
  pub form: Form,
  /// The code that goes with it: a text's sort form, or the other half of "3 of 12".
  pub partner: Option<&'static str>,
}

/// Whether stars were set or worked out, for a song and for its album. Apple's Mac app knows 0, 1 and 32: an album's
/// count as set only with 1, a song's with 0 (or not there) and 1 [binary: AMPLibraryAgent 0x1002fe078, Music 0x100ca699c].
pub const SONG_STATUS: &str = "asrs";
pub const ALBUM_STATUS: &str = "asas";
pub const COMPUTED: u8 = 32;

const fn field(
  name: &'static str,
  code: &'static str,
  form: Form,
  partner: Option<&'static str>,
) -> Field {
  Field {
    name,
    code,
    form,
    partner,
  }
}

/// Every field the tool can edit. Codes from the on-binary DMAP content-code registry; the sort
/// pairing (minm+assn, asar+assa, asal+assu) was observed in the capture.
pub const FIELDS: [Field; 44] = [
  field("title", "minm", Form::Text, Some("assn")),
  field("artist", "asar", Form::Text, Some("assa")),
  field("album", "asal", Form::Text, Some("assu")),
  field("albumArtist", "asaa", Form::Text, Some("assl")),
  field("composer", "ascp", Form::Text, Some("assc")),
  field("genre", "asgn", Form::Text, None),
  field("grouping", "agrp", Form::Text, None),
  field("comment", "ascm", Form::Text, None),
  field("year", "asyr", Form::Number, None),
  field("trackNumber", "astn", Form::Number, Some("astc")),
  field("trackCount", "astc", Form::Number, Some("astn")),
  field("discNumber", "asdn", Form::Number, Some("asdc")),
  field("discCount", "asdc", Form::Number, Some("asdn")),
  // Apple's own client never edits this one, but the server takes it.
  field("rating", "ascr", Form::Rating, None),
  // Apple's client can send these: the "sendable" flag of its field tables in AMPLibraryAgent.
  field("bpm", "asbt", Form::Number, None),
  field("compilation", "asco", Form::Int(1), None),
  field("skipShuffle", "ases", Form::Int(1), None),
  field("startTime", "asst", Form::Int(4), None),
  field("stopTime", "assp", Form::Int(4), None),
  field("rememberPosition", "asbk", Form::Int(1), None),
  field("volume", "asrv", Form::Int(1), None),
  field("equalizer", "aseq", Form::Text, None),
  field("work", "awrk", Form::Text, None),
  field("movement", "amvm", Form::Text, None),
  field("movementNumber", "amvn", Form::Number, Some("amvc")),
  field("movementCount", "amvc", Form::Number, Some("amvn")),
  field("showWork", "ajuw", Form::Int(1), None),
  field("composerAsArtist", "ajcA", Form::Int(1), None),
  field("love", "aels", Form::Int(1), None),
  field("stars", "asur", Form::Int(1), None),
  // How things are sorted, apart from how they are shown.
  field("sortTitle", "assn", Form::Text, None),
  field("sortArtist", "assa", Form::Text, None),
  field("sortAlbum", "assu", Form::Text, None),
  field("sortAlbumArtist", "assl", Form::Text, None),
  field("sortComposer", "assc", Form::Text, None),
  field("unchecked", "asdb", Form::Int(1), None),
  field("gaplessAlbum", "asgp", Form::Int(1), None),
  field("albumStars", "aslr", Form::Int(1), None),
  // Apple's client sends plays and skips as steps up (`asip`, `asis`); the server takes the totals too [live 2026-12-25].
  field("plays", "aspc", Form::Int(4), None),
  field("skips", "askp", Form::Int(4), None),
  field("lastPlayed", "aspl", Form::Day, None),
  field("lastSkipped", "askd", Form::Day, None),
  field("played", "ashp", Form::Int(1), None),
  field("resumeAt", "asbo", Form::Int(4), None),
];

/// Days since 1970 of a date like 2013-11-21.
fn day(s: &str) -> Option<i64> {
  let p: Vec<i64> = s
    .split('-')
    .map(|x| {
      x.parse()
        .ok()
        .filter(|_| x.bytes().all(|b| b.is_ascii_digit()))
    })
    .collect::<Option<_>>()?;

  let [y, m, d] = p[..] else { return None };
  let n = civil(y, m, d);

  (s.len() == 10 && (1970..2106).contains(&y) && date(n) == s).then_some(n)
}

/// Seconds since 1970 of a day, taken at noon UTC, or of a moment like 2013-11-21T08:30:05Z.
fn moment(s: &str) -> Option<i64> {
  let Some((d, t)) = s.split_once('T') else {
    return Some(day(s)? * 86400 + 43200);
  };

  let t = t.strip_suffix('Z').filter(|t| {
    t.len() == 8
      && t.bytes().enumerate().all(|(i, b)| {
        if i % 3 == 2 {
          b == b':'
        } else {
          b.is_ascii_digit()
        }
      })
  })?;

  let n: Vec<i64> = t.split(':').filter_map(|x| x.parse().ok()).collect();
  let [h, m, sec] = n[..] else { return None };

  (h < 24 && m < 60 && sec < 60).then_some(day(d)? * 86400 + h * 3600 + m * 60 + sec)
}

fn civil(y: i64, m: i64, d: i64) -> i64 {
  let y = if m <= 2 { y - 1 } else { y };
  let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
  let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;

  era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

fn date(days: i64) -> String {
  let z = days + 719468;
  let (era, doe) = (z.div_euclid(146097), z.rem_euclid(146097));
  let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let (d, m) = (
    doy - (153 * mp + 2) / 5 + 1,
    if mp < 10 { mp + 3 } else { mp - 9 },
  );

  format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

impl Form {
  /// Bytes of a value that is not text.
  pub fn width(self) -> Option<usize> {
    match self {
      Form::Text => None,
      Form::Number => Some(2),
      Form::Rating => Some(1),
      Form::Int(n) => Some(n),
      Form::Day => Some(4),
    }
  }
}

const RATINGS: [&str; 3] = ["none", "explicit", "clean"];

/// `4.5` as the library keeps it: 20 for each star.
pub fn stars(typed: &str) -> Result<u8, String> {
  let n = typed
    .parse::<f32>()
    .ok()
    .map(|n| n * 20.0)
    .filter(|n| (0.0..=100.0).contains(n) && n % 10.0 == 0.0);

  n.map(|n| n as u8)
    .ok_or_else(|| "stars go from 0 to 5, in halves".into())
}

/// The number the library keeps for a rating (`ascr`, 8 bits).
pub fn rating_code(name: &str) -> Option<u8> {
  RATINGS.iter().position(|n| *n == name).map(|n| n as u8)
}

impl Field {
  pub fn named(name: &str) -> anyhow::Result<&'static Field> {
    FIELDS.iter().find(|f| f.name == name).ok_or_else(|| {
      let all: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
      anyhow::anyhow!("unsupported field {name:?}; there are {}", all.join(", "))
    })
  }

  /// The bytes to send for a value as typed. An empty text or number clears the field.
  pub fn encode(&self, value: &str) -> anyhow::Result<Vec<u8>> {
    Ok(match self.form {
      Form::Text => value.as_bytes().to_vec(),
      Form::Number if value.is_empty() => vec![0, 0],
      Form::Number => {
        let n = Some(value)
          .filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
          .and_then(|v| v.parse::<u16>().ok());
        let n = n.ok_or_else(|| {
          anyhow::anyhow!(
            "{} is a whole number from 0 to 65535, or empty to clear it, not {value:?}",
            self.name
          )
        })?;

        n.to_be_bytes().to_vec()
      }
      Form::Day if value.is_empty() => vec![0; 4],
      Form::Day => {
        let n = moment(value).ok_or_else(|| {
          anyhow::anyhow!(
            "{} is a day like 2013-11-21, or empty to clear it, not {value:?}",
            self.name
          )
        })?;

        (n as u32).to_be_bytes().to_vec()
      }
      Form::Int(width) => {
        let n = if value.is_empty() {
          Some(0)
        } else {
          value
            .parse::<u64>()
            .ok()
            .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
        };
        let n = n.filter(|n| width == 8 || *n < 1 << (8 * width));
        let n = n.ok_or_else(|| {
          anyhow::anyhow!(
            "{} is a whole number of up to {width} byte(s), or empty to clear it, not {value:?}",
            self.name
          )
        })?;

        n.to_be_bytes()[8 - width..].to_vec()
      }
      Form::Rating => vec![
        rating_code(value)
          .ok_or_else(|| anyhow::anyhow!("a rating is explicit, clean or none, not {value:?}"))?,
      ],
    })
  }
}

/// A stored value as a person would read it. Covers song and album fields only: pins and
/// playlist fields belong to the code that owns them.
pub fn show(code: &str, bytes: &[u8]) -> String {
  if [SONG_STATUS, ALBUM_STATUS].contains(&code) {
    return if bytes == [COMPUTED] {
      "worked out by Apple"
    } else {
      "set by you"
    }
    .into();
  }

  let n = bytes.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));

  match FIELDS.iter().find(|f| f.code == code).map(|f| f.form) {
    Some(Form::Number | Form::Int(_) | Form::Day) if n == 0 => "(empty)".into(),
    Some(Form::Int(1)) if ["asur", "aslr"].contains(&code) => {
      format!("{n} ({} stars)", n as f32 / 20.0)
    }
    Some(Form::Number | Form::Int(_)) => n.to_string(),
    Some(Form::Day) => match n % 86400 {
      43200 => date(n as i64 / 86400),
      t => format!(
        "{}T{:02}:{:02}:{:02}Z",
        date(n as i64 / 86400),
        t / 3600,
        t / 60 % 60,
        t % 60
      ),
    },
    Some(Form::Rating) => RATINGS
      .get(n as usize)
      .map_or(n.to_string(), |r| r.to_string()),
    _ if bytes.is_empty() => "(empty)".into(),
    _ => format!("{:?}", String::from_utf8_lossy(bytes)),
  }
}

/// One changed track: the codes to set, and their new bytes.
pub struct TrackEdit {
  pub item_id: u32, // miid (dmap.itemid), u32 — CONFIRMED
  pub values: Vec<(String, Vec<u8>)>,
}

impl TrackEdit {
  fn encode(&self) -> Vec<u8> {
    let mut body = u32_("miid", self.item_id);
    for (code, bytes) in &self.values {
      body.extend(tlv(code, bytes));
    }

    container("mlit", &body)
  }
}

/// The whole ChangeTracks command body.
pub struct ChangeTracks {
  pub database_revision: u32, // musr: CURRENT revision from the live pull
  pub item_kind: u8,          // 2 = song
  pub login_id: u32,          // mlid (observed 0)
  pub utc_time: u32,          // mstc: Unix time the edit is sent
  pub edits: Vec<TrackEdit>,
}

impl ChangeTracks {
  pub fn encode(&self) -> Vec<u8> {
    let mut parts = u32_("mstc", self.utc_time);
    parts.extend(u32_("mlid", self.login_id));
    parts.extend(u32_("musr", self.database_revision));
    parts.extend(u8_("mikd", self.item_kind));

    let mut items = Vec::new();
    for e in &self.edits {
      items.extend(e.encode());
    }

    parts.extend(container("mlcl", &items));
    container("mebs", &parts)
  }
}

/// ChangeAlbums (edit type 7 in AMPLibraryAgent): kind 7, albums by `ajAi`. Apple's client only sends love in it.
pub fn change_album(
  revision: u32,
  utc_time: u32,
  album: &str,
  code: &str,
  value: &[u8],
) -> Vec<u8> {
  let item = container(
    "mlit",
    &[tlv("ajAi", album.as_bytes()), tlv(code, value)].concat(),
  );
  let head = [
    u32_("mstc", utc_time),
    u32_("mlid", 0),
    u32_("musr", revision),
    u8_("mikd", 7),
    container("mlcl", &item),
  ];

  container("mebs", &head.concat())
}

/// Any edit AMPLibraryAgent can build with one entry: `mebs` with `mikd` first and entries in `mlcl`,
/// the removal of a cover, or a pin command (`ajna` add, `ajnd` remove, `ajnm` move, `ajpn` change) in `mbcl` inside `ajne` [binary, sub_100217750].
pub fn any_edit(
  revision: u32,
  utc_time: u32,
  list: &str,
  kind: u8,
  key: &[u8],
  fields: &[u8],
) -> Vec<u8> {
  let head = [
    u32_("mstc", utc_time),
    u32_("mlid", 0),
    u32_("musr", revision),
  ]
  .concat();

  if list.starts_with("aj") {
    let pin = container(list, &[key, &u8_("mikd", kind), fields].concat());
    return container("ajne", &[head, container("mbcl", &pin)].concat());
  }

  let entry = container("mlit", &[key, fields].concat());
  if list == "cover-off" {
    return container(
      "ajRA",
      &[head, u8_("ajat", 1), container("mlcl", &entry)].concat(),
    );
  }

  container(
    "mebs",
    &[head, u8_("mikd", kind), container(list, &entry)].concat(),
  )
}

/// RemoveArtworkAssets (edit type 18 in AMPLibraryAgent): drop custom artwork from tracks.
/// Read from MakeEditItemsBody; same `/edit` endpoint as ChangeTracks, reply is `ajCE`.
///
/// ```text
/// ajRA { mstc; mlid=0; musr; ajat=1 (u8, 1 = artwork, 2 = lyrics); mlcl { mlit { miid } … } }
/// ```
pub fn remove_artwork(revision: u32, utc_time: u32, item_ids: &[u32]) -> Vec<u8> {
  let items: Vec<u8> = item_ids
    .iter()
    .flat_map(|id| container("mlit", &u32_("miid", *id)))
    .collect();
  let mut parts = u32_("mstc", utc_time);

  parts.extend(u32_("mlid", 0));
  parts.extend(u32_("musr", revision));
  parts.extend(u8_("ajat", 1));
  parts.extend(container("mlcl", &items));

  container("ajRA", &parts)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The title edit captured from Windows Apple Music, byte for byte.
  #[test]
  fn change_tracks_matches_capture() {
    let edit = ChangeTracks {
      database_revision: 0x01312d03,
      item_kind: 2,
      login_id: 0,
      utc_time: 0x6b223962, // 2026-12-16 07:10:26 UTC, the second it was sent
      edits: vec![TrackEdit {
        item_id: 182857270,
        values: vec![
          ("minm".into(), b"Hard Piano".to_vec()),
          ("assn".into(), b"Hard Piano (feat. Rick Ross)".to_vec()),
        ],
      }],
    };

    let mut want = Vec::new();
    for (code, len) in [("mebs", 127u32), ("mstc", 4)] {
      want.extend(code.as_bytes());
      want.extend(len.to_be_bytes());
    }

    want.extend(0x6b223962u32.to_be_bytes());
    want.extend(b"mlid\0\0\0\x04\0\0\0\0musr\0\0\0\x04\x01\x31\x2d\x03mikd\0\0\0\x01\x02");
    want.extend(b"mlcl\0\0\0\x4amlit\0\0\0\x42miid\0\0\0\x04\x0a\xe6\x2e\x36");
    want.extend(b"minm\0\0\0\x0aHard Piano");
    want.extend(b"assn\0\0\0\x1cHard Piano (feat. Rick Ross)");
    assert_eq!(edit.encode(), want);
  }

  #[test]
  fn values_as_the_library_stores_them() {
    let enc = |field: &str, v: &str| Field::named(field).unwrap().encode(v);
    assert_eq!(enc("rating", "explicit").unwrap(), [1]);
    assert_eq!(enc("rating", "none").unwrap(), [0]);
    assert!(enc("rating", "Explicit!").is_err());
    assert_eq!(enc("year", "2026").unwrap(), [0x07, 0xea]);
    assert_eq!(enc("trackNumber", "").unwrap(), [0, 0]);

    for bad in ["-1", "+3", "3/12", "3.0", " 3", "65536", "three"] {
      assert!(enc("trackCount", bad).is_err(), "{bad}");
    }

    assert!(Field::named("track").is_err());
    assert_eq!(
      enc("lastPlayed", "2013-11-21").unwrap(),
      1385035200u32.to_be_bytes()
    );
    assert_eq!(show("aspl", &1385035200u32.to_be_bytes()), "2013-11-21");
    assert_eq!(
      enc("lastPlayed", "2013-11-21T08:30:05Z").unwrap(),
      1385022605u32.to_be_bytes()
    );
    assert_eq!(
      show("aspl", &1385022605u32.to_be_bytes()),
      "2013-11-21T08:30:05Z"
    );

    for bad in [
      "2013-11-21T08:30",
      "2013-11-21T24:00:00Z",
      "2013-11-21T08:30:05",
      "T08:30:05Z",
      "2013-11-21T+8:30:05Z",
      "2013-11-31",
      "2013-1-1",
      "2013",
      "21-11-2013",
      "1969-12-31",
      "2013-11-21x",
    ] {
      assert!(enc("lastPlayed", bad).is_err(), "{bad}");
    }

    assert_eq!(
      (
        enc("love", "2").unwrap(),
        enc("stopTime", "4000").unwrap(),
        enc("love", "").unwrap()
      ),
      (vec![2], vec![0, 0, 15, 160], vec![0])
    );
    assert!(enc("love", "256").is_err() && enc("love", "-1").is_err());
    assert_eq!(
      (
        show("asyr", &[7, 0xea]),
        show("astn", &[0, 0]),
        show("minm", b"")
      ),
      ("2026".into(), "(empty)".into(), "(empty)".into())
    );
  }

  #[test]
  fn a_number_is_sixteen_bits_and_its_partner_stays_out() {
    let edit = TrackEdit {
      item_id: 1,
      values: vec![(
        "astn".into(),
        Field::named("trackNumber").unwrap().encode("3").unwrap(),
      )],
    };

    assert_eq!(
      edit.encode(),
      b"mlit\0\0\0\x16miid\0\0\0\x04\0\0\0\x01astn\0\0\0\x02\0\x03"
    );
  }

  #[test]
  fn remove_artwork_layout() {
    let want = "616a52410000005d6d73746300000004000000076d6c696400000004000000006d75737200000004\
                    01312d04616a6174000000010\
                    16d6c636c000000286d6c69740000000c6d696964000000040ae62e2e\
                    6d6c69740000000c6d696964000000040ae62e32";
    let got = remove_artwork(20000004, 7, &[182857262, 182857266]);
    assert_eq!(super::super::daap::hex(&got), want);
  }
}
