use clap::{Args, ValueEnum};
use std::path::PathBuf;

#[cfg(with_handlers)]
use crate::error::Result;
#[cfg(with_handlers)]
use crate::operations::image::{ImageFormat, ImageRequest, ImageTools, execute_image};

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum ImageFormatArg {
    /// A squashfs image of the provisioned root filesystem.
    Squashfs,
}

#[derive(Args, Debug)]
pub struct ImageArgs {
    /// Output image path.
    #[arg(long, required = true, value_name = "FILE")]
    pub output: PathBuf,

    /// RootFS image format.
    #[arg(long, value_enum, default_value_t = ImageFormatArg::Squashfs)]
    pub format: ImageFormatArg,

    /// Keep package, cache, source, ledger and build directories in the image.
    #[arg(long)]
    pub keep_build_state: bool,

    /// Write the image manifest here instead of `<output>.wright-image.toml`.
    #[arg(long, value_name = "FILE")]
    pub manifest: Option<PathBuf>,

    /// Preview the tool invocations without building anything.
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Replace an existing output file.
    #[arg(long, short = 'f')]
    pub force: bool,

    /// mksquashfs executable.
    #[arg(long, hide = true, default_value = "mksquashfs")]
    pub mksquashfs: PathBuf,
}

#[cfg(with_handlers)]
pub async fn run(args: ImageArgs, root: PathBuf, source_date_epoch: Option<u32>) -> Result<()> {
    let format = match args.format {
        ImageFormatArg::Squashfs => ImageFormat::Squashfs,
    };
    let outcome = execute_image(ImageRequest {
        root,
        source_date_epoch,
        output: args.output,
        format,
        keep_build_state: args.keep_build_state,
        manifest: args.manifest,
        dry_run: args.dry_run,
        force: args.force,
        tools: ImageTools {
            mksquashfs: args.mksquashfs,
        },
    })
    .await?;
    if !args.dry_run {
        crate::cli_output!(
            "image {} ({} bytes, sha256 {})",
            outcome.output.display(),
            outcome.bytes,
            outcome.sha256
        );
        crate::cli_output!("manifest {}", outcome.manifest.display());
    }
    Ok(())
}
