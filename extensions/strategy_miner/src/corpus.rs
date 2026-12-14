//! Historical event-archive cleaner, single-family corpus builder,
//! 2-second microstructure snapshot extractor, and regime profiler.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

/// One 2-second microstructure feature snapshot for a single binary token.
#[derive(Debug, Clone)]
pub struct MicroSnapshot {
    pub slot: i64,
    pub condition_id: String,
    pub token_id: String,
    pub asset: String,
    pub is_up: bool,
    pub time_left_sec: f64,
    pub best_bid: f64,
    pub best_ask: f64,
    pub mid: f64,
    pub obi: f64,
    pub obi_delta15: f64,
    pub mom_div_bps: f64,
    pub sr5_bps: f64,
    pub sr15_bps: f64,
    pub sr30_bps: f64,
    pub s_open_bps: f64,
    pub vol60_bps: f64,
    pub btc_sr15_bps: f64,
    pub eth_sr15_bps: f64,
    pub sol_sr15_bps: f64,
    pub btc_open_bps: f64,
    pub drop25: f64,
    pub range25: f64,
    pub avg25: f64,
    pub aligned_fav_cnt: i64,
}

/// Summary of the parsed historical corpus and its market regime breakdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusProfile {
    pub corpus_path: String,
    pub total_events: usize,
    pub rounds: usize,
    pub tokens: usize,
    pub settled_tokens: usize,
    pub snapshots: usize,
    pub regime_ticks: BTreeMap<String, usize>,
}

/// In-memory dataset ready for millisecond-level empirical pre-screening.
pub struct ParsedCorpus {
    pub profile: CorpusProfile,
    pub snapshots: Vec<MicroSnapshot>,
    /// Final binary settlement outcome per token (`1.0` = won, `0.0` = lost).
    pub outcomes: HashMap<String, f64>,
}

/// Filter raw mixed-cadence `events*.jsonl` archive files into a clean,
/// single-family Polymarket corpus with ascending-bid-safe L2 top-10 trimming.
pub fn build_clean_corpus(
    archive_files: &[PathBuf],
    output_path: &Path,
    round_sec: i64,
    top_levels: usize,
) -> Result<usize> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out_file = File::create(output_path)
        .with_context(|| format!("create clean corpus {}", output_path.display()))?;
    let mut writer = BufWriter::new(out_file);
    let mut written = 0usize;
    let mut active_tokens: HashMap<String, ()> = HashMap::new();
    let expected_ms = round_sec * 1000;

    for path in archive_files {
        let f = File::open(path).with_context(|| format!("open archive {}", path.display()))?;
        let reader = BufReader::new(f);
        for line in reader.lines() {
            let line = match line {
                Ok(l) if !l.trim().is_empty() => l,
                _ => continue,
            };
            let mut v: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let kind = v.get("k").and_then(|k| k.as_str()).unwrap_or("");
            match kind {
                "spot" => {
                    writeln!(writer, "{line}")?;
                    written += 1;
                }
                "round" => {
                    let keep_markets: Vec<Value> = v
                        .get("m")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter(|m| {
                                    let venue = m
                                        .get("venue")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("polymarket");
                                    let dur_ok = m
                                        .get("roundSec")
                                        .or_else(|| m.get("durationSec"))
                                        .and_then(|x| x.as_i64())
                                        .map(|d| d == round_sec)
                                        .unwrap_or_else(|| {
                                            let s = m.get("startMs").and_then(|x| x.as_i64());
                                            let e = m.get("endMs").and_then(|x| x.as_i64());
                                            match (s, e) {
                                                (Some(s), Some(e)) => {
                                                    (e - s - expected_ms).abs() <= 5_000
                                                }
                                                _ => true,
                                            }
                                        });
                                    venue.eq_ignore_ascii_case("polymarket") && dur_ok
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();

                    if !keep_markets.is_empty() {
                        active_tokens.clear();
                        for m in &keep_markets {
                            for key in ["upTokenId", "upToken", "downTokenId", "downToken"] {
                                if let Some(tok) = m.get(key).and_then(|x| x.as_str()) {
                                    active_tokens.insert(tok.to_string(), ());
                                }
                            }
                        }
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("m".to_string(), Value::Array(keep_markets));
                        }
                        writeln!(writer, "{}", serde_json::to_string(&v)?)?;
                        written += 1;
                    }
                }
                "books" => {
                    if active_tokens.is_empty() {
                        continue;
                    }
                    let mut filtered_books = Vec::new();
                    if let Some(books) = v.get("books").and_then(|b| b.as_array()) {
                        for b in books {
                            let tok = b.get("t").and_then(|x| x.as_str()).unwrap_or("");
                            if !active_tokens.contains_key(tok) {
                                continue;
                            }
                            let mut b_trimmed = b.clone();
                            if top_levels > 0
                                && let Some(obj) = b_trimmed.as_object_mut()
                            {
                                // Polymarket bids are often ascending (best bid at the END).
                                if let Some(bids) = obj.get("b").and_then(|x| x.as_array()) {
                                    let trimmed = trim_levels(bids, top_levels, true);
                                    obj.insert("b".to_string(), Value::Array(trimmed));
                                }
                                // Asks are ascending (best ask at the START) or descending.
                                if let Some(asks) = obj.get("a").and_then(|x| x.as_array()) {
                                    let trimmed = trim_levels(asks, top_levels, false);
                                    obj.insert("a".to_string(), Value::Array(trimmed));
                                }
                            }
                            filtered_books.push(b_trimmed);
                        }
                    }
                    if !filtered_books.is_empty() {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("books".to_string(), Value::Array(filtered_books));
                        }
                        writeln!(writer, "{}", serde_json::to_string(&v)?)?;
                        written += 1;
                    }
                }
                _ => {}
            }
        }
    }
    writer.flush()?;
    Ok(written)
}

fn level_price(lvl: &Value) -> f64 {
    lvl.as_array()
        .and_then(|a| a.first())
        .and_then(|p| {
            p.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| p.as_f64())
        })
        .unwrap_or(0.0)
}

fn trim_levels(levels: &[Value], top_n: usize, keep_highest: bool) -> Vec<Value> {
    if levels.len() <= top_n {
        return levels.to_vec();
    }
    let first = level_price(&levels[0]);
    let last = level_price(&levels[levels.len() - 1]);
    let ascending = last >= first;
    if (keep_highest && ascending) || (!keep_highest && !ascending) {
        levels[levels.len() - top_n..].to_vec()
    } else {
        levels[..top_n].to_vec()
    }
}

/// Parse a clean single-family JSONL corpus into 2-second microstructure snapshots
/// and exact binary settlement outcomes.
pub fn parse_corpus(corpus_path: &Path, round_sec: i64) -> Result<ParsedCorpus> {
    let f = File::open(corpus_path)
        .with_context(|| format!("open corpus {}", corpus_path.display()))?;
    let reader = BufReader::new(f);

    let mut tok_to_info: HashMap<String, (i64, String, bool, String)> = HashMap::new();
    let mut spot_open: HashMap<(i64, String), f64> = HashMap::new();
    let mut spot_close: HashMap<(i64, String), f64> = HashMap::new();
    let mut last_bid: HashMap<String, f64> = HashMap::new();
    let mut spot_hist: HashMap<String, VecDeque<(i64, f64)>> = HashMap::new();
    let mut mid_hist: HashMap<String, VecDeque<(i64, f64)>> = HashMap::new();
    let mut obi_hist: HashMap<String, VecDeque<(i64, f64)>> = HashMap::new();
    let mut last_snap_t: HashMap<String, i64> = HashMap::new();
    let mut cur_slot: Option<i64> = None;
    let mut cur_slot_end_ms: i64 = 0;
    let mut cur_round_tokens: Vec<(String, bool)> = Vec::new();
    let mut snapshots = Vec::new();
    let mut total_events = 0usize;
    let mut rounds = 0usize;
    let mut regime_ticks: BTreeMap<String, usize> = BTreeMap::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) if !l.trim().is_empty() => l,
            _ => continue,
        };
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        total_events += 1;
        let kind = v.get("k").and_then(|k| k.as_str()).unwrap_or("");
        let t = v.get("at").and_then(|x| x.as_i64()).unwrap_or(0);
        if t <= 0 {
            continue;
        }
        match kind {
            "round" => {
                if let Some(ms) = v.get("m").and_then(|m| m.as_array()) {
                    if ms.is_empty() {
                        continue;
                    }
                    rounds += 1;
                    let slot = (t / (round_sec * 1000)) * round_sec;
                    cur_slot = Some(slot);
                    cur_slot_end_ms = (slot + round_sec) * 1000;
                    cur_round_tokens.clear();
                    for m in ms {
                        let asset = m.get("asset").and_then(|x| x.as_str()).unwrap_or("");
                        let cond = m.get("conditionId").and_then(|x| x.as_str()).unwrap_or("");
                        let ut = m
                            .get("upTokenId")
                            .or_else(|| m.get("upToken"))
                            .and_then(|x| x.as_str());
                        let dt = m
                            .get("downTokenId")
                            .or_else(|| m.get("downToken"))
                            .and_then(|x| x.as_str());
                        if let (Some(ut), Some(dt)) = (ut, dt)
                            && !asset.is_empty()
                            && !cond.is_empty()
                        {
                            tok_to_info.insert(
                                ut.to_string(),
                                (slot, asset.to_string(), true, cond.to_string()),
                            );
                            tok_to_info.insert(
                                dt.to_string(),
                                (slot, asset.to_string(), false, cond.to_string()),
                            );
                            cur_round_tokens.push((ut.to_string(), true));
                            cur_round_tokens.push((dt.to_string(), false));
                        }
                    }
                }
            }
            "spot" => {
                let asset = v.get("s").and_then(|x| x.as_str()).unwrap_or("");
                let p = v
                    .get("p")
                    .and_then(|x| {
                        x.as_str()
                            .and_then(|s| s.parse::<f64>().ok())
                            .or_else(|| x.as_f64())
                    })
                    .unwrap_or(0.0);
                if asset.is_empty() || p <= 0.0 {
                    continue;
                }
                if let Some(slot) = cur_slot {
                    spot_open.entry((slot, asset.to_string())).or_insert(p);
                    spot_close.insert((slot, asset.to_string()), p);
                }
                let h = spot_hist.entry(asset.to_string()).or_default();
                if h.back().map(|(lt, _)| t - *lt >= 1000).unwrap_or(true) {
                    h.push_back((t, p));
                    while h.len() > 1 && t - h.front().unwrap().0 > 65_000 {
                        h.pop_front();
                    }
                }
            }
            "books" => {
                let Some(slot) = cur_slot else { continue };
                let tl = (cur_slot_end_ms - t) as f64 / 1000.0;
                if tl < 0.0 || tl > round_sec as f64 {
                    continue;
                }
                let Some(books) = v.get("books").and_then(|b| b.as_array()) else {
                    continue;
                };
                for b in books {
                    let tok = b.get("t").and_then(|x| x.as_str()).unwrap_or("");
                    let Some((tslot, asset, is_up, cond)) = tok_to_info.get(tok) else {
                        continue;
                    };
                    let (Some(bids), Some(asks)) = (
                        b.get("b").and_then(|x| x.as_array()),
                        b.get("a").and_then(|x| x.as_array()),
                    ) else {
                        continue;
                    };
                    if bids.is_empty() || asks.is_empty() {
                        continue;
                    }
                    let bb = bids.iter().map(level_price).fold(0.0f64, f64::max);
                    let ba = asks.iter().map(level_price).fold(f64::INFINITY, f64::min);
                    if bb <= 0.0 || !ba.is_finite() || ba <= bb {
                        continue;
                    }
                    let mid = 0.5 * (bb + ba);
                    last_bid.insert(tok.to_string(), bb);

                    let mh = mid_hist.entry(tok.to_string()).or_default();
                    if mh.back().map(|(lt, _)| t - *lt >= 500).unwrap_or(true) {
                        mh.push_back((t, mid));
                        while mh.len() > 1 && t - mh.front().unwrap().0 > 35_000 {
                            mh.pop_front();
                        }
                    }

                    if last_snap_t
                        .get(tok)
                        .map(|lt| t - *lt < 2000)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    last_snap_t.insert(tok.to_string(), t);

                    let ds = if *is_up { 1.0 } else { -1.0 };
                    let sr5 = spot_ret_bps(&spot_hist, asset, t, 5_000) * ds;
                    let sr15 = spot_ret_bps(&spot_hist, asset, t, 15_000) * ds;
                    let sr30 = spot_ret_bps(&spot_hist, asset, t, 30_000) * ds;
                    let vol60 = spot_vol_bps(&spot_hist, asset, t, 60_000);
                    let cur_sp = spot_hist
                        .get(asset)
                        .and_then(|h| h.back())
                        .map(|x| x.1)
                        .unwrap_or(0.0);
                    let op_sp = spot_open
                        .get(&(*tslot, asset.clone()))
                        .copied()
                        .unwrap_or(cur_sp);
                    let s_open = if op_sp > 0.0 {
                        (cur_sp - op_sp) / op_sp * 10_000.0 * ds
                    } else {
                        0.0
                    };
                    let btc_sr15 = spot_ret_bps(&spot_hist, "BTC", t, 15_000) * ds;
                    let eth_sr15 = spot_ret_bps(&spot_hist, "ETH", t, 15_000) * ds;
                    let sol_sr15 = spot_ret_bps(&spot_hist, "SOL", t, 15_000) * ds;
                    let btc_cur = spot_hist
                        .get("BTC")
                        .and_then(|h| h.back())
                        .map(|x| x.1)
                        .unwrap_or(0.0);
                    let btc_op = spot_open
                        .get(&(*tslot, "BTC".to_string()))
                        .copied()
                        .unwrap_or(btc_cur);
                    let btc_open = if btc_op > 0.0 {
                        (btc_cur - btc_op) / btc_op * 10_000.0 * ds
                    } else {
                        0.0
                    };

                    let bsz: f64 = bids.iter().rev().take(3).map(level_size).sum();
                    let asz: f64 = asks.iter().take(3).map(level_size).sum();
                    let obi = if bsz + asz > 0.0 {
                        (bsz - asz) / (bsz + asz)
                    } else {
                        0.0
                    };
                    let oh = obi_hist.entry(tok.to_string()).or_default();
                    let ref_obi15 = oh
                        .iter()
                        .rev()
                        .find(|(ot, _)| t - *ot >= 15_000)
                        .or_else(|| oh.front())
                        .map(|(_, v)| *v)
                        .unwrap_or(obi);
                    let obi_delta15 = obi - ref_obi15;
                    let mom_div_bps = sr5 - 0.5 * sr30;
                    if oh.back().map(|(lt, _)| t - *lt >= 1000).unwrap_or(true) {
                        oh.push_back((t, obi));
                        while oh.len() > 1 && t - oh.front().unwrap().0 > 20_000 {
                            oh.pop_front();
                        }
                    }

                    let mut hi25 = f64::NEG_INFINITY;
                    let mut lo25 = f64::INFINITY;
                    let mut sum25 = 0.0;
                    let mut cnt25 = 0usize;
                    for (mt, mp) in mh.iter() {
                        if t - *mt <= 25_000 {
                            if *mp > hi25 {
                                hi25 = *mp;
                            }
                            if *mp < lo25 {
                                lo25 = *mp;
                            }
                            sum25 += *mp;
                            cnt25 += 1;
                        }
                    }
                    let (drop25, range25, avg25) = if cnt25 >= 2 {
                        (hi25 - mid, hi25 - lo25, sum25 / cnt25 as f64)
                    } else {
                        (0.0, 0.0, mid)
                    };

                    let aligned_fav_cnt = cur_round_tokens
                        .iter()
                        .filter(|(rtok, rup)| {
                            *rup == *is_up && last_bid.get(rtok).copied().unwrap_or(0.0) >= 0.62
                        })
                        .count() as i64;

                    let vol_bucket = if vol60 >= 24.0 {
                        "panic_vol"
                    } else if vol60 >= 15.0 {
                        "elevated_vol"
                    } else {
                        "calm_vol"
                    };
                    *regime_ticks.entry(vol_bucket.to_string()).or_insert(0) += 1;

                    snapshots.push(MicroSnapshot {
                        slot,
                        condition_id: cond.clone(),
                        token_id: tok.to_string(),
                        asset: asset.clone(),
                        is_up: *is_up,
                        time_left_sec: tl,
                        best_bid: bb,
                        best_ask: ba,
                        mid,
                        obi,
                        obi_delta15,
                        mom_div_bps,
                        sr5_bps: sr5,
                        sr15_bps: sr15,
                        sr30_bps: sr30,
                        s_open_bps: s_open,
                        vol60_bps: vol60,
                        btc_sr15_bps: btc_sr15,
                        eth_sr15_bps: eth_sr15,
                        sol_sr15_bps: sol_sr15,
                        btc_open_bps: btc_open,
                        drop25,
                        range25,
                        avg25,
                        aligned_fav_cnt,
                    });
                }
            }
            _ => {}
        }
    }

    let mut outcomes = HashMap::new();
    for (tok, (slot, asset, is_up, _cond)) in &tok_to_info {
        let lb = last_bid.get(tok).copied().unwrap_or(0.5);
        if lb >= 0.85 {
            outcomes.insert(tok.clone(), 1.0);
        } else if lb <= 0.15 {
            outcomes.insert(tok.clone(), 0.0);
        } else if let (Some(op), Some(cl)) = (
            spot_open.get(&(*slot, asset.clone())),
            spot_close.get(&(*slot, asset.clone())),
        ) {
            let up_won = cl >= op;
            outcomes.insert(tok.clone(), if up_won == *is_up { 1.0 } else { 0.0 });
        }
    }

    let profile = CorpusProfile {
        corpus_path: corpus_path.display().to_string(),
        total_events,
        rounds,
        tokens: tok_to_info.len(),
        settled_tokens: outcomes.len(),
        snapshots: snapshots.len(),
        regime_ticks,
    };

    Ok(ParsedCorpus {
        profile,
        snapshots,
        outcomes,
    })
}

fn level_size(lvl: &Value) -> f64 {
    lvl.as_array()
        .and_then(|a| a.get(1))
        .and_then(|p| {
            p.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| p.as_f64())
        })
        .unwrap_or(0.0)
}

fn spot_ret_bps(
    spot_hist: &HashMap<String, VecDeque<(i64, f64)>>,
    asset: &str,
    now_ms: i64,
    win_ms: i64,
) -> f64 {
    let Some(h) = spot_hist.get(asset) else {
        return 0.0;
    };
    if h.len() < 2 {
        return 0.0;
    }
    let cur = h.back().unwrap().1;
    let mut ref_p = h.front().unwrap().1;
    for (ts, px) in h.iter().rev() {
        if now_ms - *ts >= win_ms {
            ref_p = *px;
            break;
        }
    }
    if ref_p <= 0.0 {
        0.0
    } else {
        (cur - ref_p) / ref_p * 10_000.0
    }
}

fn spot_vol_bps(
    spot_hist: &HashMap<String, VecDeque<(i64, f64)>>,
    asset: &str,
    now_ms: i64,
    win_ms: i64,
) -> f64 {
    let Some(h) = spot_hist.get(asset) else {
        return 0.0;
    };
    if h.len() < 3 {
        return 0.0;
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    let mut cnt = 0usize;
    for (ts, px) in h.iter().rev() {
        if now_ms - *ts <= win_ms {
            if *px < lo {
                lo = *px;
            }
            if *px > hi {
                hi = *px;
            }
            cnt += 1;
        } else {
            break;
        }
    }
    if cnt < 2 || lo <= 0.0 {
        0.0
    } else {
        (hi - lo) / lo * 10_000.0
    }
}
