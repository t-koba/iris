use super::{expect_status, validate_id, DriveItem, GraphClient, GraphError};
use reqwest::{header, StatusCode, Url};
use serde::Deserialize;
use serde_json::json;

const WRITE_FIELDS: &str =
    "id,name,parentReference,eTag,size,lastModifiedDateTime,createdDateTime,file,folder";

impl GraphClient {
    pub(super) async fn mutation_metadata(&self, id: &str) -> Result<DriveItem, GraphError> {
        let mut url = self.item_url(id, None)?;
        url.query_pairs_mut().append_pair("$select", WRITE_FIELDS);
        let item: DriveItem = self.json(url).await?;
        item.validate()?;
        if item.id != id {
            return Err(GraphError::InvalidItem);
        }
        Ok(item)
    }

    pub(super) async fn create_folder(
        &self,
        parent: &str,
        name: &str,
    ) -> Result<DriveItem, GraphError> {
        let response = self
            .graph_send(
                self.http
                    .post(self.item_url(parent, Some("children"))?)
                    .json(&json!({
                        "name": name,
                        "folder": {},
                        "@microsoft.graph.conflictBehavior": "fail"
                    })),
            )
            .await?;
        let item: DriveItem = self
            .decode_json(expect_status(response, StatusCode::CREATED)?)
            .await?;
        item.validate_child(parent, Some(name))?;
        if item.folder.is_none() {
            return Err(GraphError::InvalidItem);
        }
        Ok(item)
    }

    pub(super) async fn move_item(
        &self,
        source: &DriveItem,
        parent: &str,
        name: &str,
    ) -> Result<DriveItem, GraphError> {
        let mut body = json!({"name": name});
        if source.parent_id() != Some(parent) {
            body["parentReference"] = json!({"id": parent});
        }
        // PATCH does not have a documented atomic replace policy. Never remove or
        // modify a destination item to make room; rely on Graph's name conflict check.
        let request = self
            .http
            .patch(self.item_url(&source.id, None)?)
            .header(header::IF_MATCH, source.if_match()?)
            .json(&body);
        let response = self.graph_send(request).await?;
        let item: DriveItem = self
            .decode_json(expect_status(response, StatusCode::OK)?)
            .await?;
        item.validate_child(parent, Some(name))?;
        if item.id != source.id || !item.same_kind(source) {
            return Err(GraphError::InvalidItem);
        }
        Ok(item)
    }

    pub(super) async fn trash_item(&self, item: &DriveItem) -> Result<(), GraphError> {
        let request = self
            .http
            .delete(self.item_url(&item.id, None)?)
            .header(header::IF_MATCH, item.if_match()?);
        expect_status(self.graph_send(request).await?, StatusCode::NO_CONTENT)?;
        Ok(())
    }

    pub(super) async fn permanently_delete_item(&self, item: &DriveItem) -> Result<(), GraphError> {
        #[derive(Deserialize)]
        struct Drive {
            id: String,
        }
        // Graph only documents permanentDelete for explicit drive IDs. Resolve the
        // default drive if needed; a selected library already has its drive ID.
        let default_drive;
        let drive_id = if let Some(id) = self.drive_id.as_deref() {
            id
        } else {
            let mut url = self.endpoint(&self.drive_route());
            url.query_pairs_mut().append_pair("$select", "id");
            default_drive = self.json::<Drive>(url).await?.id;
            validate_remote_id(&default_drive)?;
            &default_drive
        };
        if item
            .parent_reference
            .as_ref()
            .and_then(|parent| parent.drive_id.as_deref())
            != Some(drive_id)
        {
            return Err(GraphError::InvalidItem);
        }
        let url = self.endpoint(&["drives", drive_id, "items", &item.id, "permanentDelete"]);
        expect_status(
            self.graph_send(self.http.post(url)).await?,
            StatusCode::NO_CONTENT,
        )?;
        Ok(())
    }

    // Introduce the colon delimiters only after the parent and name have been encoded.
    pub(super) fn named_item_action(
        &self,
        parent: &str,
        name: &str,
        action: &str,
    ) -> Result<Url, GraphError> {
        validate_remote_id(parent)?;
        validate_name(name)?;
        let [scope, drive] = self.drive_route();
        let mut url = self.endpoint(&[scope, drive, "items", parent, name]);
        let (prefix, name) = url.path().rsplit_once('/').expect("Graph endpoint path");
        let path = format!("{prefix}:/{name}:/{action}");
        url.set_path(&path);
        Ok(url)
    }
}

pub(super) fn validate_remote_id(id: &str) -> Result<(), GraphError> {
    if id.starts_with("pending:") {
        return Err(GraphError::InvalidItem);
    }
    validate_id(id)
}

pub(super) fn validate_name(name: &str) -> Result<(), GraphError> {
    if matches!(name, "" | "." | "..")
        || name.contains(['/', '\\', ':', '"', '*', '<', '>', '?', '|'])
        || name.chars().any(char::is_control)
    {
        return Err(GraphError::InvalidItem);
    }
    Ok(())
}

impl DriveItem {
    pub(super) fn parent_id(&self) -> Option<&str> {
        self.parent_reference.as_ref()?.id.as_deref()
    }

    pub(super) fn validate_child(
        &self,
        parent: &str,
        name: Option<&str>,
    ) -> Result<(), GraphError> {
        self.validate()?;
        validate_remote_id(&self.id)?;
        validate_name(&self.name)?;
        if self.id == parent
            || self.parent_id() != Some(parent)
            || name.is_some_and(|name| self.name != name)
        {
            return Err(GraphError::InvalidItem);
        }
        Ok(())
    }

    pub(super) fn same_kind(&self, other: &Self) -> bool {
        self.folder.is_some() && other.folder.is_some()
            || self.file.is_some() && other.file.is_some()
    }

    pub(super) fn if_match(&self) -> Result<header::HeaderValue, GraphError> {
        let tag = self.etag.as_deref().ok_or(GraphError::InvalidItem)?;
        // Require one strong entity tag, not a wildcard, a list, or a weak validator.
        if !tag
            .strip_prefix('"')
            .and_then(|tag| tag.strip_suffix('"'))
            .is_some_and(|opaque| {
                opaque
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b'"')
            })
        {
            return Err(GraphError::InvalidItem);
        }
        let mut value = header::HeaderValue::from_str(tag).map_err(|_| GraphError::InvalidItem)?;
        value.set_sensitive(true);
        Ok(value)
    }
}
