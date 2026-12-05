//! Multi-stage [`ImageRecipe`] compilation and execution helper on [`ImageBuildJobRunner`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_blob::BlobId;
use rvisor_image::{ImageBase, ImageOverlay, ImageReader, ImageRecipe, apply_overlay_to_image};
use rvisor_protocol::{JobId, ProjectId};

use super::runner::ImageBuildJobRunner;
use super::{ImageBuildError, ImageBuildOutcome};

const SYNTHETIC_RECIPE_DOCKERFILE: &str = ".rvisor-recipe.Dockerfile";
const DEFAULT_RECIPE_DOCKERFILE: &str = "Dockerfile";

impl ImageBuildJobRunner {
    /// Validate `recipe`, resolve any named base references (`NamedImage`, `SnapshotName`,
    /// `SnapshotId`) through the runner's configured [`rvisor_image::BaseImageResolver`],
    /// compile into a canonical `RVBS` [`rvisor_image::ImageBuildSpec`], persist it in the
    /// shared store, and execute via [`Self::execute_job_for_tenant`].
    ///
    /// When `context_blob` is `Some(id)`, the rendered recipe Dockerfile is overlaid into
    /// a derived context `RVIM` (preserving all existing context files zero-copy). When
    /// `context_blob` is `None`, a minimal scratch context containing the rendered Dockerfile
    /// is committed automatically.
    pub fn execute_recipe(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        recipe: &ImageRecipe,
        context_blob: Option<BlobId>,
        cancel: Arc<AtomicBool>,
    ) -> Result<ImageBuildOutcome, ImageBuildError> {
        if cancel.load(Ordering::Acquire) {
            self.record_cancelled();
            return Err(ImageBuildError::Cancelled);
        }

        if let Err(err) = recipe.validate() {
            self.record_failed();
            return Err(ImageBuildError::InvalidSpec(format!(
                "invalid ImageRecipe: {err}"
            )));
        }

        let mut resolved_bases: BTreeMap<String, BlobId> = BTreeMap::new();
        for (token, base) in recipe.referenced_bases() {
            match base {
                ImageBase::NamedImage(_)
                | ImageBase::SnapshotName(_)
                | ImageBase::SnapshotId(_) => {
                    let Some(resolver) = self.base_resolver() else {
                        self.record_failed();
                        return Err(ImageBuildError::InvalidSpec(format!(
                            "ImageRecipe base {token:?} requires a BaseImageResolver on ImageBuildJobRunner"
                        )));
                    };
                    let resolved = resolver
                        .resolve_base_image(&token, &recipe.platform, self.shared_store().as_ref())
                        .map_err(|err| {
                            self.record_failed();
                            ImageBuildError::Execution(err)
                        })?;
                    resolved_bases.insert(token, resolved.image_id);
                }
                ImageBase::Blob(_)
                | ImageBase::Oci(_)
                | ImageBase::Scratch
                | ImageBase::Stage(_) => {}
            }
        }

        let dockerfile_text = recipe.render_dockerfile().map_err(|err| {
            self.record_failed();
            ImageBuildError::InvalidSpec(format!("failed to render ImageRecipe Dockerfile: {err}"))
        })?;

        let dockerfile_name = if context_blob.is_some() {
            SYNTHETIC_RECIPE_DOCKERFILE
        } else {
            DEFAULT_RECIPE_DOCKERFILE
        };

        let effective_context_blob =
            self.materialize_recipe_context(context_blob, dockerfile_name, &dockerfile_text)?;

        let (_df, mut spec) = recipe
            .to_build_spec(effective_context_blob, &resolved_bases)
            .map_err(|err| {
                self.record_failed();
                ImageBuildError::InvalidSpec(format!(
                    "failed to compile ImageRecipe to ImageBuildSpec: {err}"
                ))
            })?;
        spec = spec.with_dockerfile_path(dockerfile_name);

        let (spec_blob_id, _) = spec.store(self.shared_store().as_ref()).map_err(|err| {
            self.record_failed();
            ImageBuildError::Execution(err)
        })?;

        self.execute_job_for_tenant(job_id, tenant_id, spec_blob_id, cancel)
    }

    fn materialize_recipe_context(
        &self,
        context_blob: Option<BlobId>,
        dockerfile_name: &str,
        dockerfile_text: &str,
    ) -> Result<BlobId, ImageBuildError> {
        let base_reader = match context_blob {
            Some(id) => Some(
                ImageReader::load(self.shared_store().as_ref(), &id).map_err(|err| {
                    self.record_failed();
                    ImageBuildError::InvalidSpec(format!(
                        "failed to load recipe context blob {id:?}: {err}"
                    ))
                })?,
            ),
            None => None,
        };

        let mut overlay = ImageOverlay::new();
        overlay
            .write_file(
                format!("/{dockerfile_name}"),
                dockerfile_text.as_bytes().to_vec(),
            )
            .map_err(|err| {
                self.record_failed();
                ImageBuildError::Execution(err)
            })?;

        let committed = apply_overlay_to_image(
            self.shared_store().as_ref(),
            base_reader.as_ref(),
            &overlay,
            &self.config().ingest_options,
        )
        .map_err(|err| {
            self.record_failed();
            ImageBuildError::Execution(err)
        })?;

        Ok(committed.image_id)
    }
}
