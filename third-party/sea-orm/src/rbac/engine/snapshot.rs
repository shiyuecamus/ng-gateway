use super::*;

#[derive(Debug, Default)]
pub struct RbacSnapshot {
    pub(super) resources: Vec<Resource>,
    pub(super) permissions: Vec<Permission>,
    pub(super) roles: Vec<Role>,
    pub(super) user_roles: Vec<UserRole>,
    pub(super) role_permissions: Vec<RolePermission>,
    pub(super) user_overrides: Vec<UserOverride>,
    pub(super) role_hierarchy: Vec<RoleHierarchy>,
}

impl RbacSnapshot {
    /// Create an unrestricted system where `UserId(0)` can perform any action on any resource.
    /// This is intended to be an escape hatch to bypass RBAC restrictions.
    /// Use at your own risk.
    pub fn danger_unrestricted() -> Self {
        Self {
            resources: vec![Resource {
                id: ResourceId(1),
                schema: None,
                table: WILDCARD.to_owned(),
            }],
            permissions: vec![Permission {
                id: PermissionId(1),
                action: WILDCARD.to_owned(),
            }],
            roles: vec![Role {
                id: RoleId(1),
                role: "unrestricted".to_owned(),
            }],
            user_roles: vec![UserRole {
                user_id: UserId(0),
                role_id: RoleId(1),
            }],
            role_permissions: vec![RolePermission {
                role_id: RoleId(1),
                permission_id: PermissionId(1),
                resource_id: ResourceId(1),
            }],
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl RbacSnapshot {
    pub(super) fn set_resources(&mut self, mut resources: Vec<Resource>) {
        for (i, r) in resources.iter_mut().enumerate() {
            r.id = ResourceId(i as i64 + 1);
        }
        self.resources = resources;
    }

    pub(super) fn set_permissions(&mut self, mut permissions: Vec<Permission>) {
        for (i, r) in permissions.iter_mut().enumerate() {
            r.id = PermissionId(i as i64 + 1);
        }
        self.permissions = permissions;
    }

    pub(super) fn set_roles(&mut self, mut roles: Vec<Role>) {
        for (i, r) in roles.iter_mut().enumerate() {
            r.id = RoleId(i as i64 + 1);
        }
        self.roles = roles;
    }

    pub(super) fn set_user_role(&mut self, user_id: UserId, role: &str) -> Result<(), Error> {
        let role_id = self.find_role(role)?;
        self.user_roles.push(UserRole { user_id, role_id });
        Ok(())
    }

    pub(super) fn add_role_permission<P, R>(
        &mut self,
        role: &str,
        permission: P,
        resource: R,
    ) -> Result<(), Error>
    where
        P: Into<PermissionRequest>,
        R: Into<ResourceRequest>,
    {
        let permission = permission.into();
        let resource = resource.into();
        let role_id = self.find_role(role)?;
        let permission_id = self.find_permission(&permission)?;
        let resource_id = self.find_resource(&resource)?;
        self.role_permissions.push(RolePermission {
            role_id,
            permission_id,
            resource_id,
        });
        Ok(())
    }

    pub(super) fn add_user_override<P, R>(
        &mut self,
        user_id: UserId,
        permission: P,
        resource: R,
        grant: bool,
    ) -> Result<(), Error>
    where
        P: Into<PermissionRequest>,
        R: Into<ResourceRequest>,
    {
        let permission = permission.into();
        let resource = resource.into();
        let permission_id = self.find_permission(&permission)?;
        let resource_id = self.find_resource(&resource)?;
        self.user_overrides.push(UserOverride {
            user_id,
            permission_id,
            resource_id,
            grant,
        });
        Ok(())
    }

    pub(super) fn add_role_hierarchy(&mut self, role: &str, super_role: &str) -> Result<(), Error> {
        let role_id = self.find_role(role)?;
        let super_role_id = self.find_role(super_role)?;
        self.role_hierarchy.push(RoleHierarchy {
            role_id,
            super_role_id,
        });
        Ok(())
    }

    pub(super) fn find_role(&self, role: &str) -> Result<RoleId, Error> {
        self.roles
            .iter()
            .find(|r| r.role == role)
            .map(|r| r.id)
            .ok_or_else(|| Error::RoleNotFound(role.to_owned()))
    }

    pub(super) fn find_permission(
        &self,
        permission: &PermissionRequest,
    ) -> Result<PermissionId, Error> {
        self.permissions
            .iter()
            .find(|r| r.action == permission.action)
            .map(|r| r.id)
            .ok_or_else(|| Error::PermissionNotFound(permission.action.clone()))
    }

    pub(super) fn find_resource(&self, resource: &ResourceRequest) -> Result<ResourceId, Error> {
        self.resources
            .iter()
            .find(|r| r.schema == resource.schema && r.table == resource.table)
            .map(|r| r.id)
            .ok_or_else(|| Error::ResourceNotFound(format!("{resource:?}")))
    }
}
