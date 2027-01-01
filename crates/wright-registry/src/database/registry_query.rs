use super::plans::PlanRecord;
use super::types::{Dependency, FileEntry, InstalledPackage, PackageWithPlan};
use super::{InstalledDb, ReadOnlyDb};
use crate::error::Result;

/// Read-only domain query interface for the system registry (ADR-0043, ADR-0048).
///
/// Decouples graph resolution, inspection commands, and planners from the
/// concrete SQLite connection actor and database migrations.
pub trait RegistryQuery: Send + Sync {
    /// Retrieve a plan by its canonical name.
    fn get_plan(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send;

    /// Retrieve a plan by its internal database ID.
    fn get_plan_by_id(
        &self,
        id: i64,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send;

    /// List all currently registered plans.
    fn list_plans(&self) -> impl std::future::Future<Output = Result<Vec<PlanRecord>>> + Send;

    /// Retrieve an installed part by its name.
    fn get_package(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<InstalledPackage>>> + Send;

    /// List all currently installed parts with their originating plan metadata.
    fn list_packages(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<PackageWithPlan>>> + Send;

    /// Retrieve all parts belonging to a specific plan.
    fn get_packages_by_plan_id(
        &self,
        plan_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<InstalledPackage>>> + Send;

    /// Retrieve all runtime dependencies declared for an installed part.
    fn get_dependencies(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<Dependency>>> + Send;

    /// Retrieve all file paths owned by an installed part.
    fn get_files(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<FileEntry>>> + Send;
}

impl RegistryQuery for ReadOnlyDb {
    fn get_plan(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send {
        ReadOnlyDb::get_plan(self, name)
    }

    fn get_plan_by_id(
        &self,
        id: i64,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send {
        ReadOnlyDb::get_plan_by_id(self, id)
    }

    fn list_plans(&self) -> impl std::future::Future<Output = Result<Vec<PlanRecord>>> + Send {
        ReadOnlyDb::list_plans(self)
    }

    fn get_package(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<InstalledPackage>>> + Send {
        ReadOnlyDb::get_package(self, name)
    }

    fn list_packages(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<PackageWithPlan>>> + Send {
        ReadOnlyDb::list_packages(self)
    }

    fn get_packages_by_plan_id(
        &self,
        plan_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<InstalledPackage>>> + Send {
        ReadOnlyDb::get_packages_by_plan_id(self, plan_id)
    }

    fn get_dependencies(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<Dependency>>> + Send {
        ReadOnlyDb::get_dependencies(self, package_id)
    }

    fn get_files(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<FileEntry>>> + Send {
        ReadOnlyDb::get_files(self, package_id)
    }
}

impl RegistryQuery for InstalledDb {
    fn get_plan(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send {
        (**self).get_plan(name)
    }

    fn get_plan_by_id(
        &self,
        id: i64,
    ) -> impl std::future::Future<Output = Result<Option<PlanRecord>>> + Send {
        (**self).get_plan_by_id(id)
    }

    fn list_plans(&self) -> impl std::future::Future<Output = Result<Vec<PlanRecord>>> + Send {
        (**self).list_plans()
    }

    fn get_package(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = Result<Option<InstalledPackage>>> + Send {
        (**self).get_package(name)
    }

    fn list_packages(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<PackageWithPlan>>> + Send {
        (**self).list_packages()
    }

    fn get_packages_by_plan_id(
        &self,
        plan_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<InstalledPackage>>> + Send {
        (**self).get_packages_by_plan_id(plan_id)
    }

    fn get_dependencies(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<Dependency>>> + Send {
        (**self).get_dependencies(package_id)
    }

    fn get_files(
        &self,
        package_id: i64,
    ) -> impl std::future::Future<Output = Result<Vec<FileEntry>>> + Send {
        (**self).get_files(package_id)
    }
}
