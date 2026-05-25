use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use futures::TryFutureExt;
#[allow(unused_imports)]
use itertools::Itertools;
use reqwest::Url;
use scraper_component::{scraper, TryFromElement};
use std::path::{Path, PathBuf};
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
};
use tap::prelude::*;
use tokio::process::Command;
#[allow(unused_imports)]
use tracing::{debug, error, info, instrument, trace, warn};

use crate::crawler_v2::SubsRow;

const HASH_BLK_SIZE: u64 = 65536;

/// this automates subtitle search
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// file path
    pub movie_file: PathBuf,
    /// path to patched undetected firefox
    #[arg(short, long)]
    pub firefox_path: PathBuf,
    #[arg(short, long, default_value = "eng")]
    pub language: String,
    /// you will be presented with top n values to choose from
    #[arg(short, long, default_value_t = 1)]
    pub top_n: usize,
    #[command(subcommand)]
    pub command: Option<HelperCommand>,
}

#[derive(Subcommand)]
enum HelperCommand {
    EmbedSubs {
        /// source sub file
        subs: PathBuf,
    },
}

fn create_hash(file: File, fsize: u64) -> Result<String> {
    let mut buf = [0u8; 8];
    let mut word: u64;

    let mut hash_val: u64 = fsize; // seed hash with file size

    let iterations = HASH_BLK_SIZE / 8;

    let mut reader = BufReader::with_capacity(HASH_BLK_SIZE as usize, file);

    for _ in 0..iterations {
        reader.read_exact(&mut buf)?;
        word = u64::from_ne_bytes(buf);
        hash_val = hash_val.wrapping_add(word);
    }

    reader.seek(SeekFrom::Start(fsize - HASH_BLK_SIZE))?;

    for _ in 0..iterations {
        reader.read_exact(&mut buf)?;
        word = u64::from_ne_bytes(buf);
        hash_val = hash_val.wrapping_add(word);
    }

    let hash_string = format!("{:01$x}", hash_val, 16);

    Ok(hash_string)
}

fn hash_for_file<P: AsRef<Path> + std::fmt::Debug>(path: P) -> Result<String> {
    let size = fs::metadata(&path).context("checking file size")?.len();
    if size <= HASH_BLK_SIZE {
        bail!("file too small");
    }
    create_hash(std::fs::File::open(path).context("opening file")?, size)
}
static BASE_URL: &str = "https://www.opensubtitles.org";

macro_rules! sel {
    ($sel:expr) => {
        ::scraper_component::scraper::Selector::parse($sel)
            .unwrap_or_else(|e| panic!("parsing selector: {}\n{e:?}", $sel))
    };
}

fn movie_hash_url(lang: &str, hash: String) -> Result<Url> {
    format!("{BASE_URL}/pl/search/sublanguageid-{lang}/moviehash-{hash}")
        .parse()
        .context("invalid url")
}

fn to_url_in_base(url: &str) -> Result<Url> {
    let url = match url.starts_with(BASE_URL) {
        true => url.to_string(),
        false => format!("{BASE_URL}{url}"),
    };
    url.parse().with_context(|| format!("invalid url: {url}"))
}

pub mod crawler_v2 {
    use std::collections::BTreeMap;

    use anyhow::Context;
    use itertools::Itertools;
    use scraper_component::{scraper::ElementRef, NonEmpty, TryFromElement};
    use serde::Deserialize;
    use tap::Pipe;
    use tracing::debug;

    #[derive(Deserialize, Debug)]
    #[serde(deny_unknown_fields)]
    pub struct SubsRow {
        // "": "0",
        #[serde(rename = "")]
        pub empty: serde_json::Value,
        // "#CD ": "1CD",
        #[serde(rename = "#CD")]
        pub cd: String,
        #[serde(rename = "Ocena napisów")]
        pub rating: String,
        #[serde(rename = "Pobrano")]
        pub downloaded: String,
        // "Nazwa release'a ": "Rear.Window.1954.1080p.BluRay.x265-RARBG",
        #[serde(rename = "Nazwa release'a")]
        pub release_name: String,
        // "Udostępnił": "pinkfloyd\n                ",
        #[serde(rename = "Udostępnił")]
        pub uploaded_by: String,
        // "Wysłany": "24.05.2020",
        #[serde(rename = "Wysłany")]
        pub uploaded_at: String,
    }

    impl SubsRow {
        pub fn from_map<'a>(
            map: impl IntoIterator<Item = (&'a str, &'a str)>,
        ) -> anyhow::Result<Self> {
            map.into_iter()
                .collect::<BTreeMap<_, _>>()
                .pipe_ref(serde_json::to_string_pretty)
                .context("serializing")
                .and_then(|v| {
                    serde_json::from_str::<Self>(&v)
                        .with_context(|| format!("reserializing: {v:#?}"))
                })
        }
    }

    #[derive(Debug, scraper_component::Component)]
    pub struct Row {
        #[component(selector = "td", many, map = "maybe_url")]
        pub columns: NonEmpty<String>,
    }

    fn tricky_header<'a>(element: ElementRef<'a>) -> String {
        std::iter::successors(Some(element), |e| {
            e.first_child().and_then(ElementRef::wrap)
        })
        .find_map(|v| {
            ["alt", "title"]
                .into_iter()
                .find_map(|attr| v.attr(attr))
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| element.text().map(|v| v.trim()).join(" "))
    }

    fn maybe_url<'a>(element: ElementRef<'a>) -> String {
        std::iter::successors(Some(element), |e| {
            e.first_child().and_then(ElementRef::wrap)
        })
        .find_map(|v| {
            ["href"]
                .into_iter()
                .find_map(|attr| v.attr(attr))
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| element.text().map(|v| v.trim()).join(" "))
    }

    #[derive(Debug, scraper_component::Component)]
    pub struct Table {
        #[component(selector = "tr > th", map = "tricky_header", many)]
        pub header: NonEmpty<String>,
        #[component(selector = "tr:not(:has(th))", many)]
        pub rows: NonEmpty<Row>,
    }

    impl Table {
        pub fn from_table(table: ElementRef<'_>) -> Option<Self> {
            debug!("{table:?}");
            table
                .select(&sel!("a"))
                .any(|a| {
                    a.attr("href")
                        .map(|href| href.contains("download/sub"))
                        .unwrap_or(false)
                })
                .then_some(table)
                .and_then(|t| Self::try_from_element(t).ok())
        }
        pub fn rows(&self) -> NonEmpty<BTreeMap<&str, &str>> {
            let Self { header, rows } = self;

            rows.as_ref().map(|r| {
                header
                    .iter()
                    .zip(r.columns.iter())
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect::<BTreeMap<_, _>>()
            })
        }
    }

    #[derive(Debug, scraper_component::Component)]
    pub struct Page {
        #[component(selector = "table", many, filter_map = "Table::from_table")]
        pub tables: NonEmpty<Table>,
    }
}

pub mod crawler {
    use std::convert::identity;

    use super::*;
    use anyhow::anyhow;
    use browser_proxy::{
        proxied_browser_instance::firefox::geckodriver_instance::GeckodriverSpawnOptions, solver,
    };
    use futures::TryFutureExt;
    use ordered_float::OrderedFloat;
    use scraper::{ElementRef, Html, Selector};

    impl std::fmt::Display for SubsEntry {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "[{} (rating: {})]", self.download_url, self.rating)
        }
    }
    #[derive(Debug, Clone)]
    pub struct SubsEntry {
        pub name: String,
        pub cd: String,
        pub sent: String,
        pub download_url: Url,
        pub rating: f32,
        // pub edits: i32,
        // pub imdb_rating: f32,
        // pub uploaded_by: String,
    }

    impl SubsEntry {
        fn from_table_row_element(element: ElementRef<'_>) -> Result<Self> {
            let tr_selector = Selector::parse("td").map_err(|e| anyhow!("{e:?}"))?;
            let a_selector = Selector::parse("a").map_err(|e| anyhow!("{e:?}"))?;
            let mut trs = element.select(&tr_selector);
            let mut idx: i32 = -1;
            let mut next = || {
                idx += 1;
                trs.next()
                    .ok_or_else(|| anyhow!("fetching entry number [{idx}]"))
            };
            Ok(Self {
                name: next().map(|v| v.text().join(" "))?,
                cd: next().map(|v| v.text().join(" "))?,
                sent: next().map(|v| v.text().join(" "))?,
                download_url: next().and_then(|tr| {
                    tr.select(&a_selector)
                        .next()
                        .ok_or_else(|| anyhow!("no a element"))
                        .and_then(|v| {
                            v.value()
                                .attr("href")
                                .ok_or_else(|| anyhow!("no href element"))
                                .and_then(|url| {
                                    url.parse().with_context(|| format!("invalid url: {url}"))
                                })
                        })
                        .with_context(|| format!("extracting download url from [{}]", tr.html()))
                })?,
                rating: next().and_then(|v| {
                    v.text()
                        .join(" ")
                        .trim()
                        .parse()
                        .context("rating is not a float")
                })?,
            })
        }
    }

    #[instrument(fields(url=%url))]
    pub async fn get_page(firefox_path: PathBuf, url: Url) -> Result<Html> {
        info!("fetching page");
        browser_proxy::PersonifiedClient::new(
            &browser_proxy::ClientOptions::builder()
                .headless(true)
                .block_media(true)
                .extension_websocket_port(8855)
                .geckodriver_options(GeckodriverSpawnOptions {
                    path: which::which("geckodriver").context("no geckodriver")?,
                    firefox_path: firefox_path.display().to_string(),
                    marionette_port: 8899,
                    geckodriver_port: 8898,
                    headless: true,
                    user_agent: None,
                })
                .protection_solver(
                    solver::solver_2captcha::Client::new(
                        "DUMMY KEY",
                        tokio::time::Duration::from_secs(3),
                    )
                    .context("building solver client")?,
                )
                .build(),
            browser_proxy::persona::Persona {
                fingerprint: None,
                proxy: None,
            },
        )
        .and_then(async |mut c| c.get(url.as_ref(), async |v| Ok(v.source.clone())).await)
        .await
    }

    pub fn top_rated_subs(page: String, top_n: usize) -> Result<Vec<SubsEntry>> {
        let html = Html::parse_document(&page);
        let tr_selector = sel!("tr");
        html.select(&sel!("table"))
            .filter(|table| {
                table.html().to_lowercase().pipe_deref(|table| {
                    [
                        table.contains("release"),
                        table.contains("odd"),
                        table.contains("even"),
                    ]
                    .into_iter()
                    .all(identity)
                })
            })
            .collect_vec()
            .pipe(|tables| {
                tables
                    .iter()
                    .find_map(|html| {
                        html.select(&tr_selector)
                            .skip(1)
                            .map(|tr| {
                                SubsEntry::from_table_row_element(tr)
                                    .with_context(|| format!("parsing tr:\n{}", tr.html()))
                                    .tap_err(|message| {
                                        warn!(?message, "parsing failed");
                                    })
                            })
                            .collect::<Result<Vec<_>>>()
                            .context("parsing entries")
                            .tap_ok_mut(|entries| {
                                entries.sort_by_key(|v| OrderedFloat(-v.rating));
                            })
                            .map(|entries| entries.into_iter().take(top_n).collect_vec())
                            .tap_err(|e| debug!("parsing entry {e:?}:\n{}", html.html()))
                            .ok()
                    })
                    .with_context(|| format!("could not find table among {} tables", tables.len()))
            })
    }

    pub fn sub_download_url(page: String) -> Result<Url> {
        let html = Html::parse_document(&page);
        let selector = Selector::parse("tr").map_err(|e| anyhow!("{e:?}"))?;

        html.select(&selector)
            .next()
            .ok_or_else(|| anyhow!("no element on page"))
            .and_then(|v| {
                v.value()
                    .attr("href")
                    .ok_or_else(|| anyhow!("no link present"))
                    .and_then(to_url_in_base)
            })
    }

    pub async fn get_zip(url: Url) -> Result<Vec<u8>> {
        reqwest::get(url)
            .await
            .context("fetching")?
            .bytes()
            .await
            .context("parsing page string")
            .map(|v| v.to_vec())
    }
}

fn prompt_unless_single<T: Clone + std::fmt::Display>(prompt: &str, values: Vec<T>) -> Result<T> {
    match &values[..] {
        [single] => Ok(single.clone()),
        values => inquire::Select::new(prompt, values.to_vec())
            .prompt()
            .context("invalid selection"),
    }
}

fn with_subtitles_filename(movie_file: &Path) -> Result<PathBuf> {
    movie_file
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| anyhow::anyhow!("file has no extension"))
        .map(|extension| format!("with-subs.{extension}"))
        .map(|extension| movie_file.with_extension(extension))
        .with_context(|| format!("generating a with-subs file name for [{movie_file:?}]"))
}

async fn soft_embed_subs(movie_file: &Path, subtitle_file: &Path, language: &str) -> Result<()> {
    let with_subtitles_name = with_subtitles_filename(movie_file)?;
    info!(?with_subtitles_name, "saving video with subs to new path");
    Command::new("ffmpeg")
        .arg("-i")
        .arg(movie_file.as_os_str())
        .arg("-i")
        .arg(subtitle_file.as_os_str())
        .args([
            "-map",
            "0",
            "-map",
            "1",
            "-c",
            "copy",
            "-c:s",
            "mov_text",
            "-metadata:s:s:1",
        ])
        .arg(format!("language={language}"))
        .arg(&with_subtitles_filename(movie_file)?)
        .status()
        .await
        .context("embedding the subtitles")
        .and_then(|status| {
            status
                .success()
                .then_some(())
                .ok_or_else(|| anyhow::anyhow!("bad status code: [{status:?}]"))
        })
        .tap_ok(move |_| {
            info!("file with subtitles available at {with_subtitles_name:?}");
        })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let Cli {
        firefox_path,
        movie_file,
        language,
        top_n: _,
        command,
    } = Cli::parse();
    match command {
        Some(c) => match c {
            HelperCommand::EmbedSubs { subs } => {
                soft_embed_subs(&movie_file, &subs, &language).await
            }
        },
        None => {
            info!(?movie_file, %language, "downloading");
            let hash = hash_for_file(&movie_file)?;
            info!("hash: {hash}");
            let url = movie_hash_url(&language, hash)?;
            let page = crawler::get_page(firefox_path, url)
                .and_then(async |p| {
                    tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;

                    crate::crawler_v2::Page::try_from_element(p.root_element())
                        .context("invalid page")
                })
                .await?;

            let page = page.tables.head.rows().try_map(SubsRow::from_map)?;
            let top_rated = page
                .into_iter()
                .sorted_unstable_by_key(|s| s.rating.clone())
                .last()
                .context("taking top rated")?;

            let download_url = top_rated
                .downloaded
                .pipe_deref(reqwest::Url::parse)
                .context("parsing")?;
            let zip = crawler::get_zip(download_url).await?;
            let mut zip_contents = std::io::Cursor::new(zip);
            let mut zip_reader =
                ::zip::ZipArchive::new(&mut zip_contents).context("reading zip")?;
            let files = zip_reader
                .file_names()
                .filter(|e| !e.to_lowercase().trim().ends_with(".nfo"))
                .map(|v| v.to_string())
                .sorted_unstable_by_key(|v| v.to_lowercase().ends_with(".srt"))
                .rev()
                .collect::<Vec<_>>();
            info!(?files, "found files");

            let file = prompt_unless_single("Select the subtitle file", files)
                .context("choosing subtitle file")?;

            let extension = file
                .split('.')
                .next_back()
                .ok_or_else(|| anyhow::anyhow!("this file has no extension"))?;

            let file = zip_reader
                .by_name(&file)
                .with_context(|| format!("extracting {file} from the archive"))?
                .pipe(BufReader::new)
                .bytes()
                .map(|v| v.context("invalid byte"))
                .collect::<Result<Vec<_>>>()?;
            let subtitle_file = movie_file.with_extension(extension);
            tokio::fs::write(&subtitle_file, &file)
                .await
                .with_context(|| format!("writing subtitle file to {subtitle_file:?}"))?;
            println!("{subtitle_file:?}");

            match inquire::Select::new(
                &format!(
                    "soft-embed subtitles into [{:?}]?",
                    with_subtitles_filename(&movie_file)?
                ),
                vec![true, false],
            )
            .prompt()
            .unwrap_or_default()
            {
                true => soft_embed_subs(&movie_file, &subtitle_file, &language).await,
                false => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use scraper_component::scraper::Html;
    use scraper_component::TryFromElement;
    use tap::Pipe;

    use crate::crawler_v2::SubsRow;

    fn perform_test(input: &str) -> Result<()> {
        Html::parse_document(input).pipe(|h| {
            h.root_element().pipe(|v| {
                crate::crawler_v2::Page::try_from_element(v)
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
                    .map(|p| p.tables.as_ref().map(|t| t.rows()))
                    .and_then(|r| r.try_map(|v| v.try_map(SubsRow::from_map)))
                    .map(|p| println!("{p:#?}"))
            })
        })
    }

    #[test_log::test]
    fn test_sample_1() -> Result<()> {
        perform_test(include_str!("../samples/sample-1.html"))
    }
    #[test_log::test]
    fn test_sample_2() -> Result<()> {
        perform_test(include_str!("../samples/sample-2.html"))
    }
}
