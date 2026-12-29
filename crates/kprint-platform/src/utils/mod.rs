mod cached_downloader;
mod checksums;
mod command;
mod deadline;
mod error_count_logger;
mod executable;
mod extract_zip;
mod file_path_utils;
pub mod fs;
mod get_bytes_hash;
mod get_difference;
mod lax_single_process_fs_flag;
mod logging;
mod minimum_dependency_age;
mod no_proxy;
mod npm_package;
mod npm_specifier;
pub use npm_package::*;
mod path_source;
mod pretty_print_json_text;
mod process;
mod resolve_url_or_file_path;
mod revision_routes;
mod shebang;
mod stdin_reader;
mod sync;
mod thread_cpu_time;
mod unsync;
mod update_checker;

pub use cached_downloader::*;
pub use checksums::*;
pub use command::*;
pub use deadline::*;
pub use error_count_logger::*;
pub use executable::*;
pub use extract_zip::*;
pub use file_path_utils::*;
pub use get_bytes_hash::*;
pub use get_difference::*;
pub use lax_single_process_fs_flag::*;
pub use logging::*;
pub use minimum_dependency_age::*;
pub use no_proxy::*;
pub use npm_specifier::*;
pub use path_source::*;
pub use pretty_print_json_text::*;
pub use process::*;
pub use resolve_url_or_file_path::*;
pub use revision_routes::RevisionRoutes;
pub use shebang::*;
pub use stdin_reader::*;
pub use sync::*;
pub use thread_cpu_time::*;
pub use unsync::*;
pub use update_checker::*;

pub use kprint_host_api::download_waits::*;
pub use kprint_host_api::ui::*;

pub fn replace_control_chars(text: &str) -> String {
  text
    .chars()
    .map(|c| if c.is_control() && !matches!(c, '\n' | '\t') { '\u{FFFD}' } else { c })
    .collect()
}

mod format_range;
pub use format_range::*;
