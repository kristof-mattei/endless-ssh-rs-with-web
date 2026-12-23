use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use color_eyre::eyre::{self, Context as _};
use http::HeaderMap;
use http::header::ETAG;
use maxminddb::{Mmap, geoip2};
use memmap2::MmapOptions;
use serde::Serialize;
use thiserror::Error;
use tokio::time::{Instant, interval_at, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{Level, event};

#[derive(Error, Debug)]
enum MmapError {
    #[error("I/O error: {0}")]
    Io(
        #[from]
        #[source]
        std::io::Error,
    ),
    #[error("File lock error: {0}")]
    TryLockError(
        #[from]
        #[source]
        std::fs::TryLockError,
    ),
}

#[derive(Debug, Clone, Copy, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub(crate) struct Coordinates {
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub(crate) struct Country {
    /// Two-character ISO 3166-1 alpha-2 country code. See <https://en.wikipedia.org/wiki/ISO_3166-1_alpha-2>.
    pub code: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub(crate) struct GeoInfo {
    pub country: Option<Country>,
    pub city: Option<String>,
    pub coordinates: Option<Coordinates>,
}

pub(crate) struct GeoIpReader {
    reader: ArcSwapOption<GeoIpDbWrapper>,
}

impl GeoIpReader {
    pub(crate) async fn try_init(license_key: &str) -> GeoIpReader {
        let mut backoff = INIT_INITIAL_BACKOFF;

        for attempt in 1..=INIT_ATTEMPTS {
            if let Some(geo_ip_reader) = GeoIpDbWrapper::init(license_key).await {
                return Self {
                    reader: ArcSwapOption::from_pointee(geo_ip_reader),
                };
            }

            let geo_ip_path = database_path();
            let geo_ip_path = geo_ip_path.as_path();

            // remove files so that the download will trigger again
            if let Err(db_removal) = std::fs::remove_file(geo_ip_path) {
                event!(
                    Level::ERROR,
                    ?db_removal,
                    path = %geo_ip_path.display(),
                    "Failed to delete the GeoLite2 database"
                );
            }

            if let Err(etag_removal) = std::fs::remove_file(geo_ip_path.with_extension("etag")) {
                event!(
                    Level::ERROR,
                    ?etag_removal,
                    path = %geo_ip_path.with_extension("etag").display(),
                    "Failed to delete the GeoLite2 ETAG file"
                );
            }

            if attempt < INIT_ATTEMPTS {
                event!(
                    Level::WARN,
                    attempt,
                    attempts = INIT_ATTEMPTS,
                    backoff = %humantime::format_duration(backoff),
                    "Failed to initialize the GeoLite2 database, retrying"
                );

                sleep(backoff).await;

                backoff *= 2;
            }
        }

        event!(
            Level::ERROR,
            attempts = INIT_ATTEMPTS,
            "Failed to initialize the GeoLite2 database, GeoIP lookup will be disabled"
        );

        Self::empty()
    }

    pub(crate) fn lookup(&self, ip: IpAddr) -> Option<GeoInfo> {
        // `lookup` holds this guard until it returns, so a refresh cannot replace the database during the lookup
        let reader = self.reader.load();

        let city: geoip2::City<'_> = reader
            .as_ref()?
            .db
            .lookup(ip)
            .ok()?
            .decode::<geoip2::City<'_>>()
            .ok()??;

        let country = city.country.iso_code.map(|code| Country {
            code: code.to_owned(),
            name: city.country.names.english.unwrap_or(code).to_owned(),
        });

        let city_name = city.city.names.english.map(|s| (*s).to_owned());

        let coordinates =
            city.location
                .latitude
                .zip(city.location.longitude)
                .map(|(latitude, longitude)| Coordinates {
                    latitude,
                    longitude,
                });

        Some(GeoInfo {
            country,
            city: city_name,
            coordinates,
        })
    }

    pub(crate) fn empty() -> Self {
        Self {
            reader: ArcSwapOption::empty(),
        }
    }

    /// A failed refresh leaves the current database in place.
    async fn refresh(&self, license_key: &str) {
        let geo_ip_path = database_path();

        if !should_download_database(license_key, &geo_ip_path).await {
            event!(Level::DEBUG, "GeoLite2 database up to date");

            return;
        }

        if let Err(error) = download_database(license_key, geo_ip_path.clone()).await {
            event!(
                Level::ERROR,
                ?error,
                "Failed to download the GeoLite2 database, keeping the current one"
            );

            return;
        }

        match GeoIpDbWrapper::load(&geo_ip_path) {
            Some(wrapper) => {
                self.reader.store(Some(Arc::new(wrapper)));

                event!(Level::INFO, "Refreshed the GeoLite2 database");
            },
            None => {
                event!(
                    Level::ERROR,
                    "Failed to load the downloaded GeoLite2 database, keeping the current one"
                );
            },
        }
    }
}

pub(crate) async fn refresh_forever(
    cancellation_token: CancellationToken,
    reader: Arc<GeoIpReader>,
    license_key: String,
) {
    let mut interval = interval_at(Instant::now() + REFRESH_INTERVAL, REFRESH_INTERVAL);

    loop {
        tokio::select! {
            () = cancellation_token.cancelled() => {
                break;
            },
            _instant = interval.tick() => {
                reader.refresh(&license_key).await;
            },
        }
    }
}

const GEO_IP_PATH: &str = "./.local/ip-database/GeoLite2-City.mmdb";

const INIT_ATTEMPTS: u32 = 5;

const INIT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// `MaxMind` tells users to look for updates at intervals during the day, and not to use a release schedule.
const REFRESH_INTERVAL: Duration = Duration::from_mins(60);

fn database_path() -> PathBuf {
    let geo_ip_path = Path::new(GEO_IP_PATH);

    std::path::absolute(geo_ip_path).unwrap_or_else(|_error| geo_ip_path.to_path_buf())
}

struct GeoIpDbWrapper {
    db: maxminddb::Reader<Mmap>,
}

impl GeoIpDbWrapper {
    async fn init(license_key: &str) -> Option<GeoIpDbWrapper> {
        let geo_ip_path = database_path();

        // make the parent directories of the database file, `create_dir_all` does not fail if the directories exist
        if let Some(parent) = geo_ip_path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                let path =
                    std::path::absolute(parent).unwrap_or_else(|_error| parent.to_path_buf());

                event!(Level::ERROR, ?error, structure = %path.display(), "Failed to create directory structure, writing the file will probably fail");
            }
        }

        if should_download_database(license_key, &geo_ip_path).await {
            if let Err(error) = download_database(license_key, geo_ip_path.clone()).await {
                event!(Level::ERROR, ?error, "Failed to download GeoLite2 database");

                return None;
            }
        } else {
            event!(Level::INFO, "GeoLite2 database up to date");
        }

        GeoIpDbWrapper::load(&geo_ip_path)
    }

    fn load(geo_ip_path: &Path) -> Option<GeoIpDbWrapper> {
        let mmap = match try_mmap_file(geo_ip_path) {
            Ok(mapped_file) => mapped_file,
            Err(error) => {
                event!(Level::ERROR, ?error, database_path = ?geo_ip_path.display(), "Failed to open database as mmap");

                return None;
            },
        };

        match maxminddb::Reader::from_source(mmap) {
            Ok(reader) => {
                event!(Level::INFO, geoip_path = %geo_ip_path.display(), "Loaded GeoLite2 database");

                Some(GeoIpDbWrapper { db: reader })
            },
            Err(error) => {
                event!(
                    Level::WARN,
                    ?error,
                    "Failed to parse cached GeoLite2 database"
                );

                None
            },
        }
    }
}

/// True when the database file is missing, its `ETag` file is unreadable, or the server's `ETag` differs. False when the `ETag` request fails, so the current file stays in use.
async fn should_download_database(license_key: &str, geo_ip_path: &Path) -> bool {
    let exists = std::fs::exists(geo_ip_path).is_ok_and(|verified_to_exist| verified_to_exist);

    if !exists {
        return true;
    }

    let etag_file = geo_ip_path.with_extension("etag");

    let etag = match std::fs::read_to_string(&etag_file) {
        Ok(contents) => contents,
        Err(error) => {
            event!(
                Level::WARN,
                ?error,
                path = %etag_file.display(),
                "No readable ETag file, downloading the database"
            );

            // there is nothing to compare the upstream ETag against
            return true;
        },
    };

    match get_database_etag(license_key).await {
        Ok(server_etag) => {
            // a different ETag means the remote database was updated, so download it
            server_etag != etag
        },
        Err(error) => {
            event!(
                Level::WARN,
                ?error,
                "Failed to check the GeoLite2-City ETag, keeping the current database"
            );

            false
        },
    }
}

fn get_etag(headers: &HeaderMap) -> Result<String, eyre::Report> {
    let etag = headers
        .get(ETAG)
        .map(|etag| etag.to_str().map(ToOwned::to_owned));

    let Some(etag) = etag else {
        event!(Level::ERROR, "No ETAG present on request");

        return Err(eyre::eyre!("No ETAG present on response"));
    };

    match etag {
        Ok(etag) => Ok(etag),
        Err(ref error) => {
            event!(Level::ERROR, ?error, etag = ?etag, "ETAG on response not valid ASCII");

            Err(eyre::eyre!("ETAG on response not valid ASCII"))
        },
    }
}

fn build_url(license_key: &str) -> url::Url {
    let mut url: url::Url =
        "https://download.maxmind.com/app/geoip_download?edition_id=GeoLite2-City&suffix=tar.gz"
            .parse()
            .expect("Start URL is always valid");

    url.query_pairs_mut()
        .append_pair("license_key", license_key);

    url
}

async fn get_database_etag(license_key: &str) -> Result<String, eyre::Report> {
    let url = build_url(license_key);

    event!(Level::INFO, "Checking GeoLite2-City's latest ETAG...");

    let response = reqwest::Client::new()
        .head(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to request the GeoLite2-City ETag")?;

    if !response.status().is_success() {
        return Err(eyre::eyre!(
            "The GeoLite2-City ETag request returned {}",
            response.status()
        ));
    }

    let headers = response.headers();

    get_etag(headers)
}

async fn download_database(license_key: &str, output: PathBuf) -> Result<(), eyre::Report> {
    let url = build_url(license_key);

    event!(Level::INFO, "Downloading GeoLite2-City database...");

    let response = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to request the GeoLite2-City database")?;

    if !response.status().is_success() {
        return Err(eyre::eyre!(
            "The GeoLite2-City download returned {}",
            response.status()
        ));
    }

    let etag = get_etag(response.headers())?;
    let etag_path = output.with_extension("etag");
    let download_path = output.with_extension("mmdb.part");

    let bytes = response
        .bytes()
        .await
        .map_err(reqwest::Error::without_url)
        .wrap_err("Failed to receive the GeoLite2-City database")?;

    // decompress the gz, walk through the tar until we find the entry, and write it to the output file
    tokio::task::spawn_blocking(move || {
        use flate2::read::GzDecoder;

        let decoder = GzDecoder::new(&*bytes);
        let mut archive = tar::Archive::new(decoder);

        for entry in archive
            .entries()
            .wrap_err("Failed to read the GeoLite2-City archive")?
        {
            let mut entry = entry.wrap_err("Failed to read a GeoLite2-City archive entry")?;
            let path = entry
                .path()
                .wrap_err("Failed to read a GeoLite2-City archive entry's path")?
                .into_owned();
            if path.extension().is_some_and(|ext| ext == "mmdb") {
                let _r = entry.unpack(&download_path).wrap_err_with(|| {
                    format!(
                        "Failed to unpack `{}` to `{}`",
                        path.display(),
                        download_path.display()
                    )
                })?;

                // the rename leaves the old mapping on its own inode, because a reader may still be using it
                std::fs::rename(&download_path, &output).wrap_err_with(|| {
                    format!(
                        "Failed to rename `{}` to `{}`",
                        download_path.display(),
                        output.display()
                    )
                })?;

                return Result::<(), eyre::Report>::Ok(());
            }
        }

        Err(eyre::eyre!(
            "GeoLite2-City.mmdb not found in downloaded archive"
        ))
    })
    .await
    .wrap_err("The GeoLite2-City unpack task failed")??;

    // the ETag must only exist once its database is on disk
    std::fs::write(&etag_path, etag)
        .wrap_err_with(|| format!("Failed to write `{}`", etag_path.display()))?;

    Ok(())
}

fn try_mmap_file(path: &Path) -> Result<Mmap, MmapError> {
    let file_read = std::fs::File::open(path).map_err(|error| {
        event!(
            Level::WARN,
            ?error,
            path = %path.display(),
            "No cached GeoLite2 database found"
        );

        MmapError::from(error)
    })?;

    if let Err(error) = file_read.try_lock() {
        event!(
            Level::ERROR,
            ?error,
            path = %path.display(),
            "Could not gain exclusive lock on file"
        );

        return Err(MmapError::from(error));
    }

    // SAFETY: the file is never modified in place, see `download_database`
    Ok(unsafe { MmapOptions::new().map(&file_read) }?)
}
