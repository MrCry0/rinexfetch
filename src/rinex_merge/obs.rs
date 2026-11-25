//! Per-station observation: downloads, decompresses (gzip, plus Hatanaka
//! for compact RINEX — handled transparently by `Rinex::parse`), filters
//! by requested system, converts to the requested RINEX version, and
//! writes. Per-station error isolation: one station's failure is reported
//! and skipped, never aborting the others or the nav fetch (plan §4.3,
//! §8).

use std::io::{BufReader, Cursor, Read};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use reqwest::StatusCode;
use rinex::prelude::Rinex;

use crate::cddis::auth::CddisClient;
use crate::cddis::discovery;
use crate::cddis::download::{self, DownloadError};
use crate::rinex_merge::convert_version;
use crate::stations::{self, StationIdError};
use crate::systems::{GnssSystem, matches_constellation};
use crate::time::GpsDay;
use crate::validate::{self, Report};

#[derive(Debug, thiserror::Error)]
pub enum ObsError {
    #[error(transparent)]
    InvalidStationId(#[from] StationIdError),
    #[error(
        "no obs product is published for this station on this day (unknown \
         station, or it simply didn't submit data that day)"
    )]
    NotFound,
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error("failed to decompress downloaded obs product: {0}")]
    Decompress(#[from] std::io::Error),
    #[error("failed to parse downloaded obs product: {0}")]
    Parse(#[from] rinex::prelude::ParsingError),
    #[error("failed to write obs output: {0}")]
    Write(#[from] rinex::prelude::FormattingError),
    #[error("downloaded product is not an observation RINEX file")]
    UnexpectedRecordType,
    #[error(
        "the rinex crate panicked while decompressing this station's CRINEX data \
         (raw panic message: {0}); this is a defect inside that third-party crate, \
         not a problem with this station's request, and no output was written for \
         this station"
    )]
    Panicked(String),
}

#[derive(Debug)]
pub struct StationOutcome {
    pub station: String,
    pub result: Result<PathBuf, ObsError>,
    /// Layout check of the written file; empty if nothing was written.
    pub validation: Report,
}

/// Fetches and writes obs data for every requested station, isolating
/// failures per station: a bad station ID, an unpublished/unknown
/// station, or any other per-station error is captured in that station's
/// `StationOutcome` rather than short-circuiting the rest of the list.
pub fn fetch_and_write_all(
    client: &CddisClient,
    day: GpsDay,
    stations: &[String],
    systems: &[GnssSystem],
    target_version_major: u8,
    output_dir: &Path,
) -> Vec<StationOutcome> {
    stations
        .iter()
        .map(|raw_station| {
            let result = fetch_and_write_one(
                client,
                day,
                raw_station,
                systems,
                target_version_major,
                output_dir,
            );
            let validation = match &result {
                Ok(path) => validate_written(path),
                Err(_) => Report::new(),
            };
            StationOutcome {
                station: raw_station.clone(),
                result,
                validation,
            }
        })
        .collect()
}

fn validate_written(path: &Path) -> Report {
    match std::fs::read_to_string(path) {
        Ok(text) => validate::obs::check_structure(&text),
        Err(err) => {
            let mut report = Report::new();
            report.error(
                path.display().to_string(),
                format!("cannot read back: {err}"),
            );
            report
        }
    }
}

fn fetch_and_write_one(
    client: &CddisClient,
    day: GpsDay,
    raw_station: &str,
    systems: &[GnssSystem],
    target_version_major: u8,
    output_dir: &Path,
) -> Result<PathBuf, ObsError> {
    let station = stations::validate_station_id(raw_station)?;
    let url = discovery::obs_url(day, &station);

    let gzip_bytes = match download::download(client, &url) {
        Ok(bytes) => bytes,
        Err(DownloadError::Request(err)) if err.status() == Some(StatusCode::NOT_FOUND) => {
            return Err(ObsError::NotFound);
        }
        Err(err) => return Err(err.into()),
    };

    let mut decompressed = Vec::new();
    GzDecoder::new(gzip_bytes.as_slice()).read_to_end(&mut decompressed)?;

    // The `rinex` crate runs on untrusted, externally-controlled CDDIS
    // content here too (compact RINEX/Hatanaka decompression is not just
    // a parse — it's numeric differencing over the file's own data), so
    // this call is wrapped in `catch_unwind` the same way the nav path
    // already is: a crate panic on one station's data shouldn't take
    // down the whole run.
    //
    // This isolation was originally added for a specific, now-fixed
    // defect: the crate's receiver-clock decompressor
    // (NumDiff::decompress, called from DecompressorExpert::run_clock)
    // hit a genuine i64 overflow on real, uncorrupted clock-offset data
    // (station GLSV00UKR, day 2026-243), root-caused to an off-by-one in
    // NumDiff::rotate_history that left the oldest history slot frozen at
    // its initial value instead of rotating it — reported upstream as
    // nav-solutions/rinex#426 and fixed in rinex 0.23. The isolation stays regardless: it's
    // cheap, and a third-party parser panicking on attacker-uncontrolled
    // but not rinexfetch-controlled input is exactly the situation it
    // exists for, independent of any one bug.
    panic::catch_unwind(AssertUnwindSafe(|| {
        write_filtered_obs(decompressed, systems, target_version_major, output_dir)
    }))
    .unwrap_or_else(|payload| {
        Err(ObsError::Panicked(crate::rinex_merge::panic_message(
            &payload,
        )))
    })
}

fn write_filtered_obs(
    decompressed: Vec<u8>,
    systems: &[GnssSystem],
    target_version_major: u8,
    output_dir: &Path,
) -> Result<PathBuf, ObsError> {
    let mut rinex = Rinex::parse(&mut BufReader::new(Cursor::new(decompressed)))?;

    let obs = rinex
        .record
        .as_mut_obs()
        .ok_or(ObsError::UnexpectedRecordType)?;
    obs.retain(|_key, observations| {
        observations.signals.retain(|signal| {
            systems
                .iter()
                .any(|system| matches_constellation(*system, signal.sv.constellation))
        });
        !observations.signals.is_empty() || observations.clock.is_some()
    });

    rinex.header = convert_version(rinex.header, target_version_major);
    if let Some(obs_header) = rinex.header.obs.as_mut() {
        // Force plain (uncompressed) RINEX text output rather than
        // re-emitting Compact RINEX (CRINEX), matching the nav path's
        // plain-text output and the plan's stated data flow.
        obs_header.crinex = None;
    }

    rinex.production = rinex.guess_production_attributes();

    let filename = rinex.standard_filename(false, None, None);
    let output_path = output_dir.join(filename);
    rinex.to_file(&output_path)?;

    Ok(output_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::systems::ALL_SYSTEMS;
    use std::fs;

    #[test]
    fn invalid_station_ids_are_isolated_and_never_hit_the_network() {
        // validate_station_id fails before any request is built, so this
        // never touches the network — a dummy token/client is fine, and
        // this test needs no #[ignore]/live archive access.
        let client = CddisClient::new("unused".to_string()).unwrap();
        let day = GpsDay::resolve("2026-08-01").unwrap();
        let stations = vec!["WTZR".to_string(), "not-a-station-id".to_string()];

        let outcomes = fetch_and_write_all(
            &client,
            day,
            &stations,
            &ALL_SYSTEMS,
            4,
            std::path::Path::new("/nonexistent"),
        );

        assert_eq!(outcomes.len(), 2);
        assert!(matches!(
            outcomes[0].result,
            Err(ObsError::InvalidStationId(
                StationIdError::LegacyFourCharacterId(_)
            ))
        ));
        assert!(matches!(
            outcomes[1].result,
            Err(ObsError::InvalidStationId(StationIdError::InvalidFormat(_)))
        ));
    }

    /// First 20 epochs of a real WTZR00DEU daily CRINEX 3.0 file, cut at
    /// an epoch boundary so it is itself a valid CRINEX prefix.
    const WTZR_CRX: &str = include_str!("../../tests/fixtures/obs3_wtzr_20epochs.crx");

    /// CRINEX V3 to RINEX V3
    const WTZR_EXPECTED_NAME: &str = "WTZR00XXX_R_20262740000_15M_30S_MO.rnx";

    fn signal_count(rinex: &Rinex) -> (usize, usize) {
        let obs = rinex.record.as_obs().unwrap();
        let signals = obs.values().map(|o| o.signals.len()).sum();
        let clocks = obs.values().filter(|o| o.clock.is_some()).count();
        (signals, clocks)
    }

    #[test]
    fn obs_with_incomplete_leap_seconds_header_keeps_every_epoch_and_signal() {
        let source = Rinex::parse(&mut BufReader::new(Cursor::new(WTZR_CRX.as_bytes()))).unwrap();
        // Header field from REDZ00POL_S_20242240000_01D_30S_MO.rnx,
        // reported in nav-solutions/rinex#468: the future leap field is missing.
        let leap_line = format!("{:<60}LEAP SECONDS", "    18  2326     7");
        let input = WTZR_CRX
            .lines()
            .map(|line| {
                if line
                    .get(60..)
                    .is_some_and(|label| label.trim() == "LEAP SECONDS")
                {
                    leap_line.as_str()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(input.contains(&leap_line));
        let dir = std::env::temp_dir().join("rinexfetch-obs-incomplete-leap-test");
        fs::create_dir_all(&dir).unwrap();

        for major in [3u8, 4] {
            let path = write_filtered_obs(input.as_bytes().to_vec(), &ALL_SYSTEMS, major, &dir)
                .expect("incomplete LEAP SECONDS header must not lose the station");

            assert_eq!(
                path.file_name().unwrap(),
                WTZR_EXPECTED_NAME,
                "invalid filename"
            );

            let report = validate_written(&path);
            assert!(!report.has_errors(), "RINEX {major}: {:?}", report.render());
            let written = Rinex::from_file(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert_eq!(written.header.leap.unwrap().leap, 18);
            assert_eq!(written.record.as_obs().unwrap().len(), 20);
            assert_eq!(signal_count(&written), signal_count(&source));
        }
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn wtzr_crinex_fixture_keeps_every_epoch_and_signal() {
        let source = Rinex::parse(&mut BufReader::new(Cursor::new(WTZR_CRX.as_bytes()))).unwrap();
        let (src_signals, src_clocks) = signal_count(&source);
        assert_eq!(source.record.as_obs().unwrap().len(), 20);

        let systems = crate::systems::parse_systems("all").unwrap();
        let dir = std::env::temp_dir().join("rinexfetch-obs-wtzr-test");
        fs::create_dir_all(&dir).unwrap();

        for major in [3u8, 4] {
            let path =
                write_filtered_obs(WTZR_CRX.as_bytes().to_vec(), &systems, major, &dir).unwrap();

            assert_eq!(
                path.file_name().unwrap(),
                WTZR_EXPECTED_NAME,
                "invalid filename"
            );

            let report = validate_written(&path);
            assert!(!report.has_errors(), "RINEX {major}: {:?}", report.render());
            let written = Rinex::from_file(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert_eq!(written.record.as_obs().unwrap().len(), 20);
            assert_eq!(signal_count(&written), (src_signals, src_clocks));
        }
    }
}
