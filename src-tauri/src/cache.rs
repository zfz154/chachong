//! 记住算过的文件内容：大小、文件身份和变更时间等都没变，下次就不用再读一遍。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

use crate::eye::{self, Sight};
use crate::fit::Fit;
use crate::clips::Checked;
use crate::look::Look;
use crate::model::Hash;
use crate::sound::Mark;
use crate::{setups, songs};
use crate::texts::Gist;
use crate::winfs::Identity;

/// 半年没用到的记录会清掉
const KEEP_SECONDS: i64 = 180 * 24 * 3600;
/// 比较画面或文字的算法改了就加一，旧的记录全部作废
const LOOK_VERSION: i64 = 10;

#[derive(Clone, Debug, Default)]
pub struct Known {
    pub partial: Option<Hash>,
    pub full: Option<Hash>,
    pub identity: Option<Identity>,
    pub links: u32,
}

pub struct Row {
    pub path: String,
    pub size: u64,
    pub stamp: u64,
    pub known: Known,
}

pub struct Cache {
    conn: Mutex<Connection>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn setup(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    if conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? != LOOK_VERSION {
        conn.execute_batch("DROP TABLE IF EXISTS hashes; DROP TABLE IF EXISTS looks; DROP TABLE IF EXISTS scores; DROP TABLE IF EXISTS gists; DROP TABLE IF EXISTS overlaps; DROP TABLE IF EXISTS sounds; DROP TABLE IF EXISTS clips; DROP TABLE IF EXISTS sights; DROP TABLE IF EXISTS fits; DROP TABLE IF EXISTS songs; DROP TABLE IF EXISTS setups;")?;
        conn.pragma_update(None, "user_version", LOOK_VERSION)?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS hashes(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL,
            partial BLOB, full BLOB, volume INTEGER, file_id BLOB, links INTEGER NOT NULL,
            used INTEGER NOT NULL
        ) WITHOUT ROWID;",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS looks(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL, data TEXT NOT NULL, used INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS scores(
            a BLOB NOT NULL, b BLOB NOT NULL, score REAL NOT NULL, differing_frames INTEGER NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(a, b)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS gists(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL, data TEXT NOT NULL, marks BLOB NOT NULL, used INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS overlaps(
            a BLOB NOT NULL, b BLOB NOT NULL, only_a INTEGER NOT NULL, only_b INTEGER NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(a, b)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS sounds(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL, marks BLOB NOT NULL, used INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS clips(
            a BLOB NOT NULL, b BLOB NOT NULL, data TEXT NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(a, b)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS sights(
            hash BLOB PRIMARY KEY, numbers BLOB NOT NULL, used INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS fits(
            a BLOB NOT NULL, b BLOB NOT NULL, data TEXT NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(a, b)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS songs(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL, data TEXT NOT NULL, marks BLOB NOT NULL, waves BLOB NOT NULL, used INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS setups(
            path TEXT PRIMARY KEY, size INTEGER NOT NULL, stamp INTEGER NOT NULL, data TEXT NOT NULL, used INTEGER NOT NULL
        );",
    )
}

impl Cache {
    pub fn open(path: &Path) -> Result<Cache, String> {
        let attempt = || -> rusqlite::Result<Connection> {
            let conn = Connection::open(path)?;
            setup(&conn)?;
            Ok(conn)
        };
        let conn = attempt().or_else(|_| {
            // 记录文件坏了：它只用来加速，删掉重建不影响结果
            for extra in ["", "-wal", "-shm"] {
                let mut name = path.as_os_str().to_owned();
                name.push(extra);
                let _ = std::fs::remove_file(name);
            }
            attempt()
        });
        Ok(Cache { conn: Mutex::new(conn.map_err(|e| format!("打不开扫描记录：{e}"))?) })
    }

    /// 逐个查找；大小或文件变更标记不符时重读
    pub fn lookup<'a>(
        &self,
        files: impl Iterator<Item = (&'a str, u64, u64)>,
        mut stop: impl FnMut() -> bool,
    ) -> Vec<Option<Known>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare(
            "SELECT partial, full, volume, file_id, links FROM hashes WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0",
        ) else {
            return files.map(|_| None).collect();
        };
        files
            .enumerate()
            .map(|(i, (path, size, stamp))| {
                if i % 256 == 0 && stop() {
                    return None;
                }
                query
                    .query_row(params![path, size as i64, stamp as i64], |row| {
                        let volume: Option<i64> = row.get(2)?;
                        let id: Option<[u8; 16]> = row.get(3)?;
                        Ok(Known {
                            partial: row.get(0)?,
                            full: row.get(1)?,
                            identity: volume
                                .zip(id)
                                .map(|(v, id)| Identity { volume: v as u64, id: u128::from_le_bytes(id) }),
                            links: row.get(4)?,
                        })
                    })
                    .optional()
                    .unwrap_or(None)
            })
            .collect()
    }

    fn store(&self, rows: &[Row]) -> rusqlite::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO hashes(path, size, stamp, partial, full, volume, file_id, links, used)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for row in rows {
                insert.execute(params![
                    row.path,
                    row.size as i64,
                    row.stamp as i64,
                    row.known.partial,
                    row.known.full,
                    row.known.identity.map(|i| i.volume as i64),
                    row.known.identity.map(|i| i.id.to_le_bytes()),
                    row.known.links,
                    used
                ])?;
            }
        }
        tx.commit()
    }

    /// 标记这次用到的记录，顺便清掉很久没用的
    pub fn touch<'a>(&self, paths: impl Iterator<Item = &'a str>) -> rusqlite::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let tx = conn.transaction()?;
        {
            let mut update = tx.prepare_cached("UPDATE hashes SET used = ?2 WHERE path = ?1")?;
            for path in paths {
                update.execute(params![path, used])?;
            }
            tx.execute("DELETE FROM hashes WHERE used < ?1", params![used - KEEP_SECONDS])?;
        }
        tx.commit()
    }

    // ---------- 看过的画面 ----------

    pub fn looks<'a>(&self, files: impl Iterator<Item = (&'a str, u64, u64)>, mut stop: impl FnMut() -> bool) -> Vec<Option<Look>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data FROM looks WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0") else {
            return files.map(|_| None).collect();
        };
        files
            .enumerate()
            .map(|(i, (path, size, stamp))| {
                if i % 256 == 0 && stop() {
                    return None;
                }
                let data: String = query.query_row(params![path, size as i64, stamp as i64], |r| r.get(0)).ok()?;
                serde_json::from_str(&data).ok()
            })
            .collect()
    }

    /// 看一张图或一段视频比写一条记录慢得多，所以不用攒，随看随存
    pub fn save_look(&self, path: &str, size: u64, stamp: u64, look: &Look) {
        let Ok(data) = serde_json::to_string(look) else { return };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.prepare_cached("INSERT OR REPLACE INTO looks(path, size, stamp, data, used) VALUES(?1, ?2, ?3, ?4, ?5)").and_then(
            |mut insert| insert.execute(params![path, size as i64, stamp as i64, data, now()]),
        );
    }

    pub fn touch_looks<'a>(&self, paths: impl Iterator<Item = &'a str>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut update = tx.prepare_cached("UPDATE looks SET used = ?2 WHERE path = ?1")?;
                for path in paths {
                    update.execute(params![path, used])?;
                }
                tx.execute("DELETE FROM looks WHERE used < ?1", params![used - KEEP_SECONDS])?;
                tx.execute("DELETE FROM scores WHERE used < ?1", params![used - KEEP_SECONDS])?;
            }
            tx.commit()
        };
        let _ = run();
    }

    /// 两份内容以前细比过的分数
    pub fn scores<'a>(&self, pairs: impl Iterator<Item = (&'a Hash, &'a Hash)>) -> Vec<Option<(f32, u8)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT score, differing_frames FROM scores WHERE a = ?1 AND b = ?2") else {
            return pairs.map(|_| None).collect();
        };
        pairs.map(|(a, b)| query.query_row(params![a.min(b), a.max(b)], |r| Ok((r.get(0)?, r.get(1)?))).ok()).collect()
    }

    pub fn save_scores<'a>(&self, scores: impl Iterator<Item = (&'a Hash, &'a Hash, f32, u8)>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO scores(a, b, score, differing_frames, used) VALUES(?1, ?2, ?3, ?4, ?5)")?;
                for (a, b, score, differing_frames) in scores {
                    insert.execute(params![a.min(b), a.max(b), score, differing_frames, used])?;
                }
            }
            tx.commit()
        };
        let _ = run();
    }

    // ---------- 读过的文档 ----------

    pub fn gists<'a>(&self, files: impl Iterator<Item = (&'a str, u64, u64)>, mut stop: impl FnMut() -> bool) -> Vec<Option<Gist>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data, marks FROM gists WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0") else {
            return files.map(|_| None).collect();
        };
        files
            .enumerate()
            .map(|(i, (path, size, stamp))| {
                if i % 256 == 0 && stop() {
                    return None;
                }
                let row = query.query_row(params![path, size as i64, stamp as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)));
                let (data, marks) = row.ok()?;
                let mut gist: Gist = serde_json::from_str(&data).ok()?;
                gist.marks = marks.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
                Some(gist)
            })
            .collect()
    }

    pub fn save_gist(&self, path: &str, size: u64, stamp: u64, gist: &Gist) {
        let Ok(data) = serde_json::to_string(gist) else { return };
        let marks: Vec<u8> = gist.marks.iter().flat_map(|m| m.to_le_bytes()).collect();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO gists(path, size, stamp, data, marks, used) VALUES(?1, ?2, ?3, ?4, ?5, ?6)")
            .and_then(|mut insert| insert.execute(params![path, size as i64, stamp as i64, data, marks, now()]));
    }

    pub fn touch_gists<'a>(&self, paths: impl Iterator<Item = &'a str>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut update = tx.prepare_cached("UPDATE gists SET used = ?2 WHERE path = ?1")?;
                for path in paths {
                    update.execute(params![path, used])?;
                }
                tx.execute("DELETE FROM gists WHERE used < ?1", params![used - KEEP_SECONDS])?;
                tx.execute("DELETE FROM overlaps WHERE used < ?1", params![used - KEEP_SECONDS])?;
            }
            tx.commit()
        };
        let _ = run();
    }

    /// 两份文档以前细比过：各有多少字是对方没有的
    pub fn overlaps<'a>(&self, pairs: impl Iterator<Item = (&'a Hash, &'a Hash)>) -> Vec<Option<(u32, u32)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT only_a, only_b FROM overlaps WHERE a = ?1 AND b = ?2") else {
            return pairs.map(|_| None).collect();
        };
        pairs
            .map(|(a, b)| {
                let (x, y) = query.query_row(params![a.min(b), a.max(b)], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
                Some(if a <= b { (x, y) } else { (y, x) })
            })
            .collect()
    }

    pub fn save_overlaps<'a>(&self, list: impl Iterator<Item = (&'a Hash, &'a Hash, (u32, u32))>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO overlaps(a, b, only_a, only_b, used) VALUES(?1, ?2, ?3, ?4, ?5)")?;
                for (a, b, (x, y)) in list {
                    let (x, y) = if a <= b { (x, y) } else { (y, x) };
                    insert.execute(params![a.min(b), a.max(b), x, y, used])?;
                }
            }
            tx.commit()
        };
        let _ = run();
    }

    // ---------- 听过的视频 ----------

    pub fn sounds<'a>(&self, files: impl Iterator<Item = (&'a str, u64, u64)>, mut stop: impl FnMut() -> bool) -> Vec<Option<Vec<Mark>>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT marks FROM sounds WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0") else {
            return files.map(|_| None).collect();
        };
        let number = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
        files
            .map(|(path, size, stamp)| {
                if stop() {
                    return None;
                }
                let data: Vec<u8> = query.query_row(params![path, size as i64, stamp as i64], |r| r.get(0)).ok()?;
                Some(data.chunks_exact(8).map(|b| Mark { kind: number(&b[..4]), at: number(&b[4..]) }).collect())
            })
            .collect()
    }

    pub fn save_sound(&self, path: &str, size: u64, stamp: u64, marks: &[Mark]) {
        let data: Vec<u8> = marks.iter().flat_map(|m| [m.kind.to_le_bytes(), m.at.to_le_bytes()]).flatten().collect();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO sounds(path, size, stamp, marks, used) VALUES(?1, ?2, ?3, ?4, ?5)")
            .and_then(|mut insert| insert.execute(params![path, size as i64, stamp as i64, data, now()]));
    }

    pub fn touch_sounds<'a>(&self, paths: impl Iterator<Item = &'a str>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut update = tx.prepare_cached("UPDATE sounds SET used = ?2 WHERE path = ?1")?;
                for path in paths {
                    update.execute(params![path, used])?;
                }
                tx.execute("DELETE FROM sounds WHERE used < ?1", params![used - KEEP_SECONDS])?;
                tx.execute("DELETE FROM clips WHERE used < ?1", params![used - KEEP_SECONDS])?;
            }
            tx.commit()
        };
        let _ = run();
    }

    /// 以前细比过的片段，前一个是短的
    pub fn clips<'a>(&self, pairs: impl Iterator<Item = (&'a Hash, &'a Hash)>) -> Vec<Option<Checked>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data FROM clips WHERE a = ?1 AND b = ?2") else {
            return pairs.map(|_| None).collect();
        };
        pairs
            .map(|(a, b)| {
                let data: String = query.query_row(params![a, b], |r| r.get(0)).ok()?;
                serde_json::from_str(&data).ok()
            })
            .collect()
    }

    pub fn save_clip(&self, a: &Hash, b: &Hash, checked: &Checked) {
        let Ok(data) = serde_json::to_string(checked) else { return };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO clips(a, b, data, used) VALUES(?1, ?2, ?3, ?4)")
            .and_then(|mut insert| insert.execute(params![a, b, data, now()]));
    }

    // ---------- AI 看过的 ----------

    /// 每份内容的几幅画面各变成的一串数
    pub fn sights<'a>(&self, hashes: impl Iterator<Item = &'a Hash>, mut stop: impl FnMut() -> bool) -> Vec<Option<Vec<Sight>>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT numbers FROM sights WHERE hash = ?1") else {
            return hashes.map(|_| None).collect();
        };
        hashes
            .enumerate()
            .map(|(i, hash)| {
                if i % 256 == 0 && stop() {
                    return None;
                }
                let data: Vec<u8> = query.query_row(params![hash], |r| r.get(0)).ok()?;
                let numbers: Vec<f32> = data.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
                (!numbers.is_empty() && numbers.len() % eye::SIZE == 0).then(|| numbers.chunks_exact(eye::SIZE).map(<[f32]>::to_vec).collect())
            })
            .collect()
    }

    pub fn save_sight(&self, hash: &Hash, sights: &[Sight]) {
        let data: Vec<u8> = sights.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO sights(hash, numbers, used) VALUES(?1, ?2, ?3)")
            .and_then(|mut insert| insert.execute(params![hash, data, now()]));
    }

    pub fn touch_sights<'a>(&self, hashes: impl Iterator<Item = &'a Hash>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut update = tx.prepare_cached("UPDATE sights SET used = ?2 WHERE hash = ?1")?;
                for hash in hashes {
                    update.execute(params![hash, used])?;
                }
                tx.execute("DELETE FROM sights WHERE used < ?1", params![used - KEEP_SECONDS])?;
                tx.execute("DELETE FROM fits WHERE used < ?1", params![used - KEEP_SECONDS])?;
            }
            tx.commit()
        };
        let _ = run();
    }

    /// 以前核对过的位置；里面那层空着表示核对过、对不上
    pub fn fits<'a>(&self, pairs: impl Iterator<Item = (&'a Hash, &'a Hash)>) -> Vec<Option<Option<Fit>>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data FROM fits WHERE a = ?1 AND b = ?2") else {
            return pairs.map(|_| None).collect();
        };
        pairs
            .map(|(a, b)| {
                let data: String = query.query_row(params![a.min(b), a.max(b)], |r| r.get(0)).ok()?;
                let fit: Option<Fit> = serde_json::from_str(&data).ok()?;
                Some(fit.map(|f| Fit { first_inside: f.first_inside == (a <= b), ..f }))
            })
            .collect()
    }

    pub fn save_fits<'a>(&self, list: impl Iterator<Item = (&'a Hash, &'a Hash, Option<Fit>)>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO fits(a, b, data, used) VALUES(?1, ?2, ?3, ?4)")?;
                for (a, b, fit) in list {
                    let fit = fit.map(|f| Fit { first_inside: f.first_inside == (a <= b), ..f });
                    let data = serde_json::to_string(&fit).unwrap_or_default();
                    insert.execute(params![a.min(b), a.max(b), data, used])?;
                }
            }
            tx.commit()
        };
        let _ = run();
    }

    // ---------- 听过的音乐、认过的安装包 ----------

    pub fn songs<'a>(&self, files: impl Iterator<Item = (&'a str, u64, u64)>, mut stop: impl FnMut() -> bool) -> Vec<Option<songs::Note>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data, marks, waves FROM songs WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0") else {
            return files.map(|_| None).collect();
        };
        let list = |b: Vec<u8>| -> Vec<u32> { b.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect() };
        files
            .map(|(path, size, stamp)| {
                if stop() {
                    return None;
                }
                let get = |r: &rusqlite::Row| -> rusqlite::Result<(String, Vec<u8>, Vec<u8>)> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) };
                let (data, marks, waves) = query.query_row(params![path, size as i64, stamp as i64], get).ok()?;
                let note: songs::Note = serde_json::from_str(&data).ok()?;
                let marks = list(marks).chunks_exact(2).map(|m| Mark { kind: m[0], at: m[1] }).collect();
                Some(songs::Note { marks, waves: list(waves), ..note })
            })
            .collect()
    }

    pub fn save_song(&self, path: &str, size: u64, stamp: u64, note: &songs::Note) {
        let Ok(data) = serde_json::to_string(note) else { return };
        let marks: Vec<u8> = note.marks.iter().flat_map(|m| [m.kind.to_le_bytes(), m.at.to_le_bytes()]).flatten().collect();
        let waves: Vec<u8> = note.waves.iter().flat_map(|w| w.to_le_bytes()).collect();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO songs(path, size, stamp, data, marks, waves, used) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .and_then(|mut insert| insert.execute(params![path, size as i64, stamp as i64, data, marks, waves, now()]));
    }

    pub fn setups<'a>(&self, files: impl Iterator<Item = (&'a str, u64, u64)>, mut stop: impl FnMut() -> bool) -> Vec<Option<setups::Note>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut query) = conn.prepare("SELECT data FROM setups WHERE path = ?1 AND size = ?2 AND stamp = ?3 AND ?3 != 0") else {
            return files.map(|_| None).collect();
        };
        files
            .map(|(path, size, stamp)| {
                if stop() {
                    return None;
                }
                let data: String = query.query_row(params![path, size as i64, stamp as i64], |r| r.get(0)).ok()?;
                serde_json::from_str(&data).ok()
            })
            .collect()
    }

    pub fn save_setup(&self, path: &str, size: u64, stamp: u64, note: &setups::Note) {
        let Ok(data) = serde_json::to_string(note) else { return };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn
            .prepare_cached("INSERT OR REPLACE INTO setups(path, size, stamp, data, used) VALUES(?1, ?2, ?3, ?4, ?5)")
            .and_then(|mut insert| insert.execute(params![path, size as i64, stamp as i64, data, now()]));
    }

    /// `table` 只能是 songs 或 setups
    pub fn touch_notes<'a>(&self, table: &'static str, paths: impl Iterator<Item = &'a str>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let used = now();
        let run = || -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            {
                let mut update = tx.prepare_cached(&format!("UPDATE {table} SET used = ?2 WHERE path = ?1"))?;
                for path in paths {
                    update.execute(params![path, used])?;
                }
                tx.execute(&format!("DELETE FROM {table} WHERE used < ?1"), params![used - KEEP_SECONDS])?;
            }
            tx.commit()
        };
        let _ = run();
    }

    pub fn clear(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch("DELETE FROM hashes; DELETE FROM looks; DELETE FROM scores; DELETE FROM gists; DELETE FROM overlaps; DELETE FROM sounds; DELETE FROM clips; DELETE FROM sights; DELETE FROM fits; DELETE FROM songs; DELETE FROM setups; VACUUM;").map_err(|e| format!("清除扫描记录失败：{e}"))
    }
}

/// 攒一批再写，每隔几秒落盘一次：中途停止或断电，已经算好的也不会白费
pub struct Writer<'a> {
    cache: &'a Cache,
    pending: Mutex<(Vec<Row>, Instant)>,
}

impl<'a> Writer<'a> {
    pub fn new(cache: &'a Cache) -> Self {
        Writer { cache, pending: Mutex::new((Vec::new(), Instant::now())) }
    }

    pub fn push(&self, row: Row) {
        let batch = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.0.push(row);
            if pending.0.len() < 2000 && pending.1.elapsed().as_secs() < 3 {
                return;
            }
            pending.1 = Instant::now();
            std::mem::take(&mut pending.0)
        };
        let _ = self.cache.store(&batch);
    }

    pub fn flush(&self) {
        let batch = std::mem::take(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()).0);
        if !batch.is_empty() {
            let _ = self.cache.store(&batch);
        }
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}
