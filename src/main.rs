use std::{
	env::current_dir,
	fs::{self, File},
	path::PathBuf,
	time::Duration
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use fn_error_context::context;
use glacier_commons::{
	game::{GamePlatform, GlacierGame, StorePlatform},
	game_detection::detect_installs,
	hash_list::HASH_LIST,
	metadata::{LanguageCode, ReferenceFlags, ResourceMetadata, ResourceType, RuntimeID}
};
use glacier_ini::IniFileSystem;
use indicatif::{ParallelProgressIterator, ProgressBar, ProgressIterator, ProgressStyle};
use itertools::Itertools;
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rpkg_rs::resource::{
	package_builder::{PackageBuilder, PackageResourceBuilder},
	partition_manager::{PartitionManager, PartitionManagerPar},
	pdefs::PartitionId,
	resource_package::{PackageVersion, ResourcePackage, ResourceReferenceFlags},
	resource_partition::PatchId
};
use serde::Serialize;
use serde_json::ser::PrettyFormatter;
use tryvial::try_fn;
use walkdir::WalkDir;

#[derive(Parser, Clone)]
#[command(version, about, long_about = None)]
struct Args {
	#[clap(subcommand)]
	pub command: Command
}

#[derive(Subcommand, Clone)]
pub enum Command {
	Probe {
		/// The RPKG file(s) to probe.
		#[clap(required = true)]
		rpkg: Vec<PathBuf>,

		/// The game version of the RPKG file(s).
		version: GlacierGameWrapper
	},

	Extract {
		#[clap(subcommand)]
		source: Source,

		/// Where to extract to. If not specified, will extract to the current directory.
		#[clap(short, long)]
		output: Option<PathBuf>,

		/// Whether to list the resources that would be extracted, instead of actually extracting them.
		#[clap(short, long)]
		list: bool
	},

	GenerateRpkg {
		/// The game version to generate the RPKG file for.
		version: GlacierGameWrapper,

		/// The type of RPKG file to generate.
		partition_type: PartitionType,

		/// The index of the partition to generate.
		partition_index: u8,

		/// The patch level of the generated RPKG. If set to 0, will generate a base RPKG.
		patch: u8,

		/// The input folder containing the resources to pack.
		input: PathBuf,

		/// The path for the generated RPKG. If not specified, will output to the current directory.
		output: Option<PathBuf>,

		/// Whether to use legacy flags for resource references. Disabled by default.
		#[clap(long)]
		legacy_flags: bool,

		/// The LZ4 compression level to use for compressed resources. Defaults to 1.
		#[clap(long, default_value = "1")]
		compression_level: i32,

		/// The RPKG file version to output. Defaults to RPKGv2 for games that support it, otherwise falls back to RPKGv1.
		#[clap(long)]
		rpkg_version: Option<RpkgVersion>,

		/// For patch files, a list of resources that should be included in the patch's unneeded resources list, rendering them inaccessible by the game from that partition.
		#[clap(long)]
		unneeded_resources: Vec<RuntimeID>
	}
}

#[derive(Subcommand, Clone)]
pub enum Source {
	/// Extract from one or more RPKG files.
	FromRpkg {
		/// The RPKG file(s) to extract from.
		#[clap(required = true)]
		rpkg: Vec<PathBuf>,

		/// The game version of the RPKG file(s).
		version: GlacierGameWrapper,

		#[clap(subcommand)]
		resources: Resources
	},

	/// Extract from a given game install.
	FromGame {
		/// The path to the game's Retail folder.
		retail_path: PathBuf,

		#[clap(subcommand)]
		resources: Resources
	},

	/// Extract from an installed copy of the game, found automatically.
	FromInstalled {
		/// The game version to extract from.
		#[clap(short = 'v', long)]
		version: Option<GlacierGameWrapper>,

		/// The game platform to extract from.
		#[clap(short, long)]
		platform: Option<StorePlatformWrapper>,

		#[clap(subcommand)]
		resources: Resources
	}
}

#[derive(Subcommand, Clone)]
pub enum Resources {
	/// Extract one or more specific resources by their RuntimeIDs.
	Resource {
		#[clap(required = true)]
		resource: Vec<RuntimeID>
	},

	/// Extract all resources of one or more specific types.
	ResourcesOfType {
		#[clap(required = true)]
		ty: Vec<ResourceType>
	},

	/// Extract all resources.
	All
}

#[derive(ValueEnum, Clone)]
pub enum PartitionType {
	Standard,
	Addon,
	Dlc
}

impl From<PartitionType> for rpkg_rs::resource::pdefs::PartitionType {
	fn from(partition_type: PartitionType) -> Self {
		match partition_type {
			PartitionType::Standard => Self::Standard,
			PartitionType::Addon => Self::Addon,
			PartitionType::Dlc => Self::Dlc
		}
	}
}

#[derive(ValueEnum, Clone)]
pub enum RpkgVersion {
	V1,
	V2
}

impl From<RpkgVersion> for PackageVersion {
	fn from(version: RpkgVersion) -> Self {
		match version {
			RpkgVersion::V1 => Self::RPKGv1,
			RpkgVersion::V2 => Self::RPKGv2
		}
	}
}

impl Resources {
	#[try_fn]
	#[context("Failed to get list of resources")]
	pub fn in_rpkgs(self, rpkgs: &[ResourcePackage]) -> Result<Vec<RuntimeID>> {
		let mut resources = match self {
			Self::Resource { resource } => resource,
			Self::ResourcesOfType { ty } => rpkgs
				.iter()
				.flat_map(|rpkg| {
					rpkg.resources()
						.iter()
						.filter(|(_, res)| ty.iter().any(|&t| t == res.data_type()))
						.map(|(id, _)| id)
						.map(|id| id.try_into())
				})
				.collect::<Result<_, _>>()?,
			Self::All => rpkgs
				.iter()
				.flat_map(|rpkg| rpkg.resources().keys().map(|id| id.try_into()))
				.collect::<Result<_, _>>()?
		};

		resources.sort_unstable();
		resources.dedup();

		resources
	}

	#[try_fn]
	#[context("Failed to get list of resources")]
	pub fn in_game(self, game: &PartitionManager) -> Result<Vec<RuntimeID>> {
		let mut resources = match self {
			Self::Resource { resource } => resource,
			Self::ResourcesOfType { ty } => game
				.partitions
				.iter()
				.flat_map(|partition| {
					partition
						.latest_resources()
						.into_iter()
						.filter(|(res, _)| ty.iter().any(|&t| t == res.data_type()))
						.map(|(res, _)| res.rrid().try_into())
				})
				.collect::<Result<_, _>>()?,
			Self::All => game
				.partitions
				.iter()
				.flat_map(|partition| {
					partition
						.latest_resources()
						.into_iter()
						.map(|(res, _)| res.rrid().try_into())
				})
				.collect::<Result<_, _>>()?
		};

		resources.sort_unstable();
		resources.dedup();

		resources
	}
}

#[derive(ValueEnum, Clone)]
pub enum GlacierGameWrapper {
	H1,
	H2,
	H3,
	FL
}

impl From<GlacierGameWrapper> for GlacierGame {
	fn from(wrapper: GlacierGameWrapper) -> Self {
		match wrapper {
			GlacierGameWrapper::H1 => Self::H1,
			GlacierGameWrapper::H2 => Self::H2,
			GlacierGameWrapper::H3 => Self::H3,
			GlacierGameWrapper::FL => Self::FL
		}
	}
}

#[derive(ValueEnum, Clone)]
pub enum StorePlatformWrapper {
	Steam,
	Epic,
	GOG,
	Microsoft
}

impl From<StorePlatformWrapper> for StorePlatform {
	fn from(wrapper: StorePlatformWrapper) -> Self {
		match wrapper {
			StorePlatformWrapper::Steam => Self::Steam,
			StorePlatformWrapper::Epic => Self::Epic,
			StorePlatformWrapper::GOG => Self::GOG,
			StorePlatformWrapper::Microsoft => Self::Microsoft
		}
	}
}

fn to_rrid(resource: RuntimeID) -> rpkg_rs::resource::runtime_resource_id::RuntimeResourceID {
	if resource.is_agnostic() {
		resource.as_u64() | ((GamePlatform::PC.tag().unwrap() as u64) << 56)
	} else {
		resource.as_u64()
	}
	.into()
}

#[try_fn]
fn main() -> Result<()> {
	let cwd = current_dir().unwrap();

	let args = Args::parse();
	match args.command {
		Command::Probe { rpkg, version } => {
			HASH_LIST.load_cached()?;

			let version = GlacierGame::from(version);
			let languages: &[LanguageCode] = match version {
				GlacierGame::H1 | GlacierGame::H2 => &[
					"xx".parse()?,
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"mx".parse()?,
					"br".parse()?,
					"pl".parse()?,
					"cn".parse()?,
					"jp".parse()?,
					"tc".parse()?
				],
				GlacierGame::H3 => &[
					"xx".parse()?,
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"cn".parse()?,
					"tc".parse()?,
					"jp".parse()?
				],
				GlacierGame::FL => &[
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"mx".parse()?,
					"br".parse()?,
					"pl".parse()?,
					"cn".parse()?,
					"jp".parse()?,
					"tc".parse()?,
					"ko".parse()?,
					"tr".parse()?,
					"uk".parse()?
				]
			};

			let rpkg_count = rpkg.len() as u64;
			let rpkg_paths = rpkg.to_owned();
			let rpkgs = rpkg
				.into_iter()
				.progress_with(
					ProgressBar::new(rpkg_count)
						.with_message("Loading RPKGs")
						.with_prefix(">")
						.with_style(
							ProgressStyle::default_bar()
								.template("{prefix:.green} {msg:.blue} {wide_bar} {human_pos}/{human_len}")?
						)
				)
				.map(|rpkg| ResourcePackage::from_file(&rpkg, version.into()).context("Invalid RPKG file"))
				.collect::<Result<Vec<_>>>()?;

			for (rpkg, rpkg_path) in rpkgs.into_iter().zip(rpkg_paths) {
				println!("{}", rpkg_path.display());
				println!("Version: {:?}", rpkg.version());
				println!("Contains legacy references: {}", rpkg.has_legacy_references());
				println!(
					"\nUnneeded resources:{}",
					if rpkg.unneeded_resource_ids().is_empty() {
						" N/A"
					} else {
						""
					}
				);

				for id in rpkg.unneeded_resource_ids() {
					let id = RuntimeID::try_from(id)?;
					println!("\t{}", id.to_hash());
					println!(
						"\t\t{}",
						id.get_path_or_hint()
							.map_or_else(|| "No path".into(), |p| p.to_string())
					);
				}

				println!("\nResources:{}", if rpkg.resources().is_empty() { " N/A" } else { "" });

				for (id, info) in rpkg.resources() {
					let id = RuntimeID::try_from(id)?;
					println!("\t{}.{}", id.to_hash(), info.data_type());
					println!(
						"\t\t{}",
						id.get_path_or_hint()
							.map_or_else(|| "No path".into(), |p| p.to_string())
					);
					println!("\t\tOffset: {}", info.data_offset());
					println!(
						"\t\tCompressed: {}{}",
						info.is_compressed(),
						info.compressed_size()
							.map_or_else(|| "".to_string(), |s| format!(" ({s} bytes compressed)"))
					);
					println!("\t\tScrambled: {}", info.is_scrambled());
					println!("\t\tSize: {} bytes", info.size());
					println!(
						"\t\tSystem memory requirement: {} bytes",
						info.system_memory_requirement()
					);
					println!(
						"\t\tVideo memory requirement: {} bytes",
						info.video_memory_requirement()
					);
					println!(
						"\t\tReferences:{}",
						if info.references().is_empty() { " N/A" } else { "" }
					);
					for (ref_id, flags) in info.references() {
						let ref_id = RuntimeID::try_from(ref_id)?;
						let flags = ReferenceFlags::from_rpkg_rs(*flags, languages).context("Unknown language")?;
						println!(
							"\t\t\t{}\t{:?}\t{}\t{}{}",
							ref_id.to_hash(),
							flags.reference_type,
							flags.acquired,
							flags.language.map_or_else(|| "N/A".into(), |l| l.to_string()),
							if let Some(path_or_hint) = ref_id.get_path_or_hint() {
								format!("\t{}", path_or_hint)
							} else {
								"".into()
							}
						);
					}
				}
			}
		}

		Command::Extract { source, output, list } => {
			HASH_LIST.load_cached()?;

			match source {
				Source::FromRpkg {
					rpkg,
					version,
					resources
				} => {
					let version = GlacierGame::from(version);
					let languages: &[LanguageCode] = match version {
						GlacierGame::H1 | GlacierGame::H2 => &[
							"xx".parse()?,
							"en".parse()?,
							"fr".parse()?,
							"it".parse()?,
							"de".parse()?,
							"es".parse()?,
							"ru".parse()?,
							"mx".parse()?,
							"br".parse()?,
							"pl".parse()?,
							"cn".parse()?,
							"jp".parse()?,
							"tc".parse()?
						],
						GlacierGame::H3 => &[
							"xx".parse()?,
							"en".parse()?,
							"fr".parse()?,
							"it".parse()?,
							"de".parse()?,
							"es".parse()?,
							"ru".parse()?,
							"cn".parse()?,
							"tc".parse()?,
							"jp".parse()?
						],
						GlacierGame::FL => &[
							"en".parse()?,
							"fr".parse()?,
							"it".parse()?,
							"de".parse()?,
							"es".parse()?,
							"ru".parse()?,
							"mx".parse()?,
							"br".parse()?,
							"pl".parse()?,
							"cn".parse()?,
							"jp".parse()?,
							"tc".parse()?,
							"ko".parse()?,
							"tr".parse()?,
							"uk".parse()?
						]
					};

					let rpkg_count = rpkg.len() as u64;
					let rpkgs = rpkg
						.into_iter()
						.progress_with(
							ProgressBar::new(rpkg_count)
								.with_message("Loading RPKGs")
								.with_prefix(">")
								.with_style(
									ProgressStyle::default_bar()
										.template("{prefix:.green} {msg:.blue} {wide_bar} {human_pos}/{human_len}")?
								)
						)
						.map(|rpkg| ResourcePackage::from_file(&rpkg, version.into()).context("Invalid RPKG file"))
						.collect::<Result<Vec<_>>>()?;

					let resources = resources.in_rpkgs(&rpkgs)?;
					resources
						.par_iter()
						.progress_with(
							ProgressBar::new(resources.len() as u64)
								.with_message("Extracting resources")
								.with_prefix(">")
								.with_style(
									ProgressStyle::default_bar()
										.template("{prefix:.green} {msg:.blue} {wide_bar} {human_pos}/{human_len}")?
								)
						)
						.try_for_each(|&resource| {
							for rpkg in &rpkgs {
								if let Some(res_info) = rpkg.resources().get(&to_rrid(resource)) {
									let output = if resources.len() == 1 {
										output.to_owned().unwrap_or_else(|| {
											cwd.join(format!("{}.{}", resource.to_hash(), res_info.data_type()))
										})
									} else {
										let output = output.as_ref().map_or_else(
											|| {
												cwd.join("output").join(format!(
													"{}.{}",
													resource.to_hash(),
													res_info.data_type()
												))
											},
											|output| {
												output.join(format!("{}.{}", resource.to_hash(), res_info.data_type()))
											}
										);
										if !list {
											fs::create_dir_all(output.parent().unwrap())?;
										}
										output
									};

									let meta = ResourceMetadata::from_rpkg_rs(res_info, languages)
										.context("Resource metadata is invalid")?;

									let data = rpkg
										.read_resource(&to_rrid(resource))
										.context("Couldn't extract resource data")?;

									if list {
										println!("{}.{}", resource.to_hash(), meta.resource_type);
									} else {
										meta.serialize(&mut serde_json::Serializer::with_formatter(
											&mut File::create(output.with_added_extension("metadata.json"))?,
											PrettyFormatter::with_indent(b"\t")
										))?;
										fs::write(output, data)?;
									}

									return Ok(());
								}
							}

							bail!("No such resource in the given RPKG(s)");
						})?;
				}

				Source::FromGame { .. } | Source::FromInstalled { .. } => {
					let (game_path, version, resources) = match source {
						Source::FromGame { retail_path, resources } => {
							if retail_path.join("HITMAN3.exe").is_file() {
								(retail_path, GlacierGame::H3, resources)
							} else if retail_path.join("HITMAN2.exe").is_file() {
								(retail_path, GlacierGame::H2, resources)
							} else if retail_path.join("HITMAN.exe").is_file() {
								(retail_path, GlacierGame::H1, resources)
							} else if retail_path.join("HITMANFL.exe").is_file() {
								(retail_path, GlacierGame::FL, resources)
							} else {
								bail!("Invalid game path");
							}
						}

						Source::FromInstalled {
							version,
							platform,
							resources
						} => {
							let version = version.map(GlacierGame::from);
							let platform = platform.map(StorePlatform::from);
							let install = detect_installs()?
								.into_iter()
								.find(|install| {
									version.is_none_or(|g| install.version == g)
										&& platform.is_none_or(|p| install.platform == p)
								})
								.context("Couldn't find any installed game matching the given parameters")?;

							(install.path, install.version, resources)
						}

						_ => unreachable!()
					};

					let progress = ProgressBar::new_spinner()
						.with_style(
							ProgressStyle::default_spinner()
								.template("{spinner:.green} {prefix:.blue} {msg}")?
								.tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
						)
						.with_prefix("Loading")
						.with_message("game files");

					progress.enable_steady_tick(Duration::from_millis(100));

					let languages = format!(
						"xx,{}",
						IniFileSystem::from_path(
							game_path.join("thumbs.dat"),
							rpkg_rs::GlacierGame::from(version).into()
						)?
						.option("application/AvailableTextLocales")?
					)
					.split(',')
					.map(|l| l.trim().try_into())
					.collect::<Result<Vec<_>, _>>()?;

					let game_files = PartitionManager::from_game_par(game_path, version.into(), true)?;

					progress.finish();

					let resources = resources.in_game(&game_files)?;
					resources
						.par_iter()
						.progress_with(
							ProgressBar::new(resources.len() as u64)
								.with_message("Extracting resources")
								.with_prefix(">")
								.with_style(
									ProgressStyle::default_bar()
										.template("{prefix:.green} {msg:.blue} {wide_bar} {human_pos}/{human_len}")?
								)
						)
						.try_for_each(|&resource| {
							let rrid = to_rrid(resource);
							for partition in &game_files.partitions {
								if partition.contains(&rrid) {
									let meta =
										ResourceMetadata::from_rpkg_rs(partition.get_resource_info(&rrid)?, &languages)
											.context("Resource metadata is invalid")?;

									let data = partition
										.read_resource(&rrid)
										.context("Couldn't extract resource data")?;

									let output = if resources.len() == 1 {
										output.to_owned().unwrap_or_else(|| {
											cwd.join(format!("{}.{}", resource.to_hash(), meta.resource_type))
										})
									} else {
										let output = output.as_ref().map_or_else(
											|| {
												cwd.join("output").join(format!(
													"{}.{}",
													resource.to_hash(),
													meta.resource_type
												))
											},
											|output| {
												output.join(format!("{}.{}", resource.to_hash(), meta.resource_type))
											}
										);
										if !list {
											fs::create_dir_all(output.parent().unwrap())?;
										}
										output
									};

									if list {
										println!("{}.{}", resource.to_hash(), meta.resource_type);
									} else {
										meta.serialize(&mut serde_json::Serializer::with_formatter(
											&mut File::create(output.with_added_extension("metadata.json"))?,
											PrettyFormatter::with_indent(b"\t")
										))?;
										fs::write(output, data)?;
									}

									return Ok(());
								}
							}

							bail!("No such resource in the given game");
						})?;
				}
			}
		}

		Command::GenerateRpkg {
			version,
			partition_type,
			partition_index,
			patch,
			input,
			output,
			legacy_flags,
			compression_level,
			rpkg_version,
			unneeded_resources
		} => {
			let version = GlacierGame::from(version);

			let languages: &[LanguageCode] = match version {
				GlacierGame::H1 | GlacierGame::H2 => &[
					"xx".parse()?,
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"mx".parse()?,
					"br".parse()?,
					"pl".parse()?,
					"cn".parse()?,
					"jp".parse()?,
					"tc".parse()?
				],
				GlacierGame::H3 => &[
					"xx".parse()?,
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"cn".parse()?,
					"tc".parse()?,
					"jp".parse()?
				],
				GlacierGame::FL => &[
					"en".parse()?,
					"fr".parse()?,
					"it".parse()?,
					"de".parse()?,
					"es".parse()?,
					"ru".parse()?,
					"mx".parse()?,
					"br".parse()?,
					"pl".parse()?,
					"cn".parse()?,
					"jp".parse()?,
					"tc".parse()?,
					"ko".parse()?,
					"tr".parse()?,
					"uk".parse()?
				]
			};

			let mut builder = PackageBuilder::new_with_patch_id(
				PartitionId {
					part_type: partition_type.into(),
					index: partition_index as usize
				},
				match patch {
					0 => PatchId::Base,
					x => PatchId::Patch(x as usize)
				},
				version.into()
			);

			let files = WalkDir::new(&input).sort_by_file_name().into_iter().collect_vec();
			let progress = ProgressBar::new(files.len() as u64)
				.with_message("Processing resources")
				.with_prefix(">")
				.with_style(
					ProgressStyle::default_bar()
						.template("{prefix:.green} {msg:.blue} {wide_bar} {human_pos}/{human_len}")?
				);

			for file in files.into_iter().progress_with(progress.clone()) {
				let file = file?;
				let file = file.path();
				if file.is_file() {
					if let Some(name) = file.file_name()
						&& let Some(name) = name.to_str()
						&& let Some((id, ext)) = name.split_once('.')
					{
						if ext.chars().count() == 4 && ext.chars().all(|x| x.is_ascii_uppercase()) {
							let meta = file.with_added_extension("metadata.json");
							let meta = if meta.is_file() {
								serde_json::from_reader::<_, ResourceMetadata>(File::open(meta)?)
									.context("Failed to read resource metadata")?
							} else {
								let resource_type = ext.parse::<ResourceType>()?;
								ResourceMetadata {
									id: id.parse::<RuntimeID>()?,
									resource_type,
									compressed: ResourceMetadata::infer_compressed(resource_type),
									scrambled: ResourceMetadata::infer_scrambled(resource_type),
									references: vec![]
								}
							};
							let data = fs::read(file)?;
							let meta = meta.to_extended(&data, version)?;
							let mut resource = PackageResourceBuilder::from_memory(
								to_rrid(meta.core_info.id),
								meta.core_info.resource_type.as_ref(),
								data,
								meta.core_info.compressed.then_some(compression_level),
								meta.core_info.scrambled
							)?;
							resource.with_memory_requirements(
								meta.system_memory_requirement,
								meta.video_memory_requirement
							);
							resource.with_references(meta.core_info.references.into_iter().map(|x| {
								(
									to_rrid(x.id),
									if legacy_flags {
										ResourceReferenceFlags::Legacy(x.flags.as_legacy().into())
									} else {
										ResourceReferenceFlags::Standard(
											x.flags.as_modern(languages).expect("Unknown language").into()
										)
									}
								)
							}));
							builder.with_resource(resource);
							continue;
						} else if ext.ends_with(".metadata.json") {
							continue;
						}
					}

					progress.println(format!(
						"Ignoring file {} because its extension is invalid.",
						file.display()
					));
				}
			}

			builder.with_unneeded_resources(unneeded_resources.into_iter().map(to_rrid));

			let progress = ProgressBar::new_spinner()
				.with_style(
					ProgressStyle::default_spinner()
						.template("{spinner:.green} {prefix:.blue} {msg}")?
						.tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
				)
				.with_prefix("Generating")
				.with_message("RPKG file");

			progress.enable_steady_tick(Duration::from_millis(100));

			builder.build_to_file(
				rpkg_version
					.unwrap_or(match version {
						GlacierGame::FL | GlacierGame::H3 => RpkgVersion::V2,
						GlacierGame::H1 | GlacierGame::H2 => RpkgVersion::V1
					})
					.into(),
				output.unwrap_or_else(|| cwd.join(input.with_added_extension("rpkg")))
			)?;

			progress.finish();
		}
	}
}
