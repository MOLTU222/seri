//! Compare tempo candidates in their actual on-disk representation.
use super::{envelope, olafit, rsfit};
use crate::{codec, object};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeSet, ops::Range, path::Path};

pub(super) struct Fit {
    pub params: Value,
    pub coefficients: Vec<i32>,
    pub range: Range<usize>,
}

pub(super) struct Track<'a> {
    samples: Vec<i32>,
    ids: Vec<&'a str>,
    depths: Vec<u8>,
    offsets: &'a [usize],
    sample_rate: u32,
}

// A tempo change moves block boundaries. Read the original only once for
// fitting, then reference just the blocks touched by each filter's support.
pub(super) fn tracks<'a>(
    dir: &Path,
    previous: &'a super::Audio<'_>,
    frames: usize,
) -> Result<Vec<Track<'a>>> {
    if frames < 4096 || previous.frames > i32::MAX as usize || previous.frames < 2048 {
        return Ok(Vec::new());
    }
    let mut tracks: Vec<_> = (0..previous.format.channels)
        .map(|ch| Track {
            samples: Vec::new(),
            offsets: &previous.offsets,
            sample_rate: previous.format.rate,
            depths: Vec::new(),
            ids: previous.blocks.iter().map(|row| row[ch]).collect(),
        })
        .collect();
    previous.visit(dir, |pcm, n| {
        for (track, source) in tracks.iter_mut().zip(pcm) {
            track.samples.try_reserve(n)?;
            track.samples.extend(object::samples(&source.data));
            track.depths.push(source.depth);
        }
        Ok(())
    })?;
    Ok(tracks)
}

impl Track<'_> {
    fn encode(
        &self,
        kind: &str,
        fit: Fit,
        target: &[i32],
        bits: u8,
        limit: u8,
    ) -> Result<Option<Vec<u8>>> {
        // Select just the blocks intersecting [start, end). An end exactly
        // on a boundary must not pull the following block into the window.
        let first = self.offsets[1..].partition_point(|&end| end <= fit.range.start);
        let stop = self.offsets[..self.ids.len()].partition_point(|&start| start < fit.range.end);
        let cat = &self.ids[first..stop];
        let depth = self.depths[first..stop].iter().copied().max().unwrap_or(0);
        if cat.len() > 64 || depth >= limit.min(64) {
            return Ok(None);
        }
        let deps = cat.iter().copied().collect::<BTreeSet<_>>();
        let window =
            json!({"cat":cat,"off":fit.range.start-self.offsets[first],"len":fit.range.len()});
        let header = json!({"type":"pcm","enc":"delta","deps":deps,"p":{
            "bits":bits,"base":window,"hist":null,"depth":depth+1
        }});
        let diff = json!({(kind):fit.params});
        let y = codec::render_source(
            &diff,
            &fit.coefficients,
            &self.samples[fit.range],
            target.len(),
        )?;
        object::best_pcm_delta(&header, diff, &fit.coefficients, &y, target, true)
    }

    pub(super) fn candidate(
        &self,
        pcm: &[u8],
        start: usize,
        frames: usize,
        limit: u8,
        full_size: usize,
    ) -> Result<Option<Vec<u8>>> {
        if limit == 0 || frames == 0 || pcm.len() < 10 + 4096 * 4 {
            return Ok(None);
        }
        let target: Vec<_> = object::samples(pcm).collect();
        let mut best: Option<Vec<u8>> = None;
        let mut consider = |kind: &str, fit: Option<Fit>| -> Result<bool> {
            if let Some(fit) = fit
                && let Some(record) = self.encode(kind, fit, &target, pcm[1], limit)?
                && best.as_ref().is_none_or(|old| record.len() < old.len())
            {
                best = Some(record);
            }
            Ok(best
                .as_ref()
                .is_some_and(|b| b.len() as u64 * 100 < full_size as u64 * 45))
        };
        if consider("rs", rsfit::fit(&self.samples, &target, start, frames))? {
            return Ok(best);
        }
        let hint = self.samples.len() as f64 / frames as f64;
        let expected = start as f64 * hint;
        let local = envelope::estimate(&self.samples, &target, expected, hint, self.sample_rate);
        if let Some(seed) = local
            && ((seed.rate - 1.).abs() > 0.0001 || (seed.origin - start as f64).abs() > 3.)
            && let Some(line) = envelope::refine_rs(&self.samples, &target, &seed)
            && consider(
                "rs",
                rsfit::fit_at(&self.samples, &target, line.origin, line.rate),
            )?
        {
            return Ok(best);
        }
        // A splice can defeat a single linear fit. Try shorter windows and
        // let the greedy overlap search follow changes between anchors.
        let mut anchors = Vec::new();
        if let Some(seed) = local {
            anchors.push((target.len() / 2, seed));
        }
        // Even a strong match at unit speed may be dominated by unedited
        // sections on either side of a shorter stretch.
        if local.is_none_or(|x| x.score < 0.90 || (x.rate - 1.).abs() < 0.0005) {
            let width = target.len().div_ceil(6).max(4096);
            for (i, part) in target.chunks(width).enumerate() {
                let offset = i * width;
                if let Some(mut seed) = envelope::estimate(
                    &self.samples,
                    part,
                    expected + offset as f64 * hint,
                    hint,
                    self.sample_rate,
                ) {
                    seed.origin -= offset as f64 * seed.rate;
                    anchors.push((offset + part.len() / 2, seed));
                }
            }
        }
        if anchors.is_empty() && (0.5..=2.).contains(&hint) {
            anchors.push((
                0,
                envelope::Estimate {
                    rate: hint,
                    origin: expected,
                    score: 0.,
                },
            ));
        }
        if anchors.iter().any(|(_, line)| {
            (line.rate - 1.).abs() > 0.0005 || (line.origin - start as f64).abs() > 16.
        }) {
            consider("ola", olafit::fit(&self.samples, &target, start, &anchors))?;
        }
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rs_window_uses_only_the_intersecting_variable_blocks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lengths = [2048, 4096, 2048, 1024];
        let samples: Vec<i32> = (0..9216).map(|i| i * 17 - 45000).collect();
        let pcm = |s: &[i32]| {
            let mut bytes = vec![b'i', 24];
            bytes.extend((s.len() as u64).to_le_bytes());
            bytes.extend(s.iter().flat_map(|x| x.to_le_bytes()));
            bytes
        };
        let mut rows = Vec::new();
        let mut pos = 0;
        for n in lengths {
            rows.push([object::put(
                dir.path(),
                "pcm",
                &pcm(&samples[pos..pos + n]),
            )?]);
            pos += n;
        }
        let descriptor = json!({
            "block":3000,"blocks":rows,"frames":samples.len(),"lens":lengths,
            "carry":0,"restart":4,"parts":null,
            "format":{"kind":"flac","sample":"i","bits":24,"channels":1,"rate":48000},
            "file":{"sha256":"0".repeat(64),"exact":"samples","size":0}
        });
        let audio = super::super::Audio::parse(&descriptor)?;
        let tracks = tracks(dir.path(), &audio, samples.len())?;
        let range = 2305..8192;
        let target = &samples[range.clone()];
        let fit = Fit {
            params: json!({"T":2,"P":4,"q":2,"c":0,"r":1_i64<<32,"n":target.len()}),
            coefficients: vec![4, 0, 3, 1, 2, 2, 1, 3, 0, 4],
            range,
        };
        let record = tracks[0].encode("rs", fit, target, 24, 1)?.unwrap();
        let len = u32::from_le_bytes(record[4..8].try_into()?) as usize;
        let h = object::parse(&record[8..8 + len])?;
        assert_eq!(
            h["p"]["base"],
            json!({"cat":[rows[1][0], rows[2][0]], "off":257,"len":target.len()})
        );
        assert_eq!(codec::decode(dir.path(), &record)?.data, pcm(target));
        Ok(())
    }

    #[test]
    fn transformed_sources_use_arx_and_gain_arx() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut state = 11_u32;
        let samples: Vec<_> = (0..48000)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                state as i32 >> 11
            })
            .collect();
        let mut pcm = vec![b'i', 24];
        pcm.extend((samples.len() as u64).to_le_bytes());
        pcm.extend(samples.iter().flat_map(|x| x.to_le_bytes()));
        let id = object::put(dir.path(), "pcm", &pcm)?;
        let track = Track {
            offsets: &[0, samples.len()],
            samples,
            ids: vec![&id],
            depths: vec![0],
            sample_rate: 48000,
        };
        let n = 40960;
        let starts: Vec<_> = (0..=40).map(|i| i * 1120).collect();
        let params = json!({"N":2048,"t0":-1024,"q":11,"s":starts,"n":n});
        let coefficients: Vec<i32> = (0..=1024).map(|i| 2 * i).collect();
        let y = codec::render_source(&json!({"ola":params}), &coefficients, &track.samples, n)?;
        for model in [2, 3] {
            let mut last = 0;
            let target: Vec<_> = y
                .iter()
                .enumerate()
                .map(|(i, x)| {
                    last = (3 * x + last + 2) >> 2;
                    if model == 2 {
                        last
                    } else {
                        (i as i64 * i64::from(last) / n as i64) as i32
                    }
                })
                .collect();
            let fit = Fit {
                params: params.clone(),
                coefficients: coefficients.clone(),
                range: 0..track.samples.len(),
            };
            let record = track.encode("ola", fit, &target, 24, 1)?.unwrap();
            let decoded = codec::decode(dir.path(), &record)?;
            assert!(object::samples(&decoded.data).eq(target));
            let len = u32::from_le_bytes(record[4..8].try_into()?) as usize;
            let body = &record[len + 8..];
            let size = u32::from_le_bytes(body[4..8].try_into()?) as usize;
            let h = object::parse(&zstd::bulk::decompress(&body[20..20 + size], 1 << 20)?)?;
            assert_eq!(h["ops"][0]["m"], model);
            assert_eq!(h["ops"][0]["src"], 1);
        }
        Ok(())
    }

    #[test]
    fn delta_crosses_repeated_blocks_and_obeys_depth_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pcm = |samples: &[i32]| {
            let mut data = vec![b'i', 24];
            data.extend((samples.len() as u64).to_le_bytes());
            data.extend(samples.iter().flat_map(|x| x.to_le_bytes()));
            data
        };
        let mut state = 42_u32;
        let cycle: Vec<_> = (0..8192)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state as i32) >> 11
            })
            .collect();
        let id = object::put(dir.path(), "pcm", &pcm(&cycle))?;
        let track = Track {
            samples: cycle.repeat(3),
            ids: vec![&id; 3],
            depths: vec![0; 3],
            offsets: &[0, 8192, 16384, 24576],
            sample_rate: 48000,
        };
        let start = 14000_usize;
        let total = track.samples.len() * 2;
        let target = pcm(&(start..start + 8192)
            .map(|i| (track.samples[i / 2] + track.samples[i.div_ceil(2)]) / 2)
            .collect::<Vec<_>>());
        assert!(track.candidate(&target, start, total, 0, 10000)?.is_none());
        let record = track.candidate(&target, start, total, 1, 10000)?.unwrap();
        let len = u32::from_le_bytes(record[4..8].try_into()?) as usize;
        let h = object::parse(&record[8..8 + len])?;
        assert_eq!(h["p"]["base"]["cat"], json!([id, id]));
        let decoded = codec::decode(dir.path(), &record)?;
        assert_eq!(decoded.deps, [id]);
        assert_eq!(decoded.depth, 1);
        assert_eq!(decoded.data, target);
        Ok(())
    }
}
