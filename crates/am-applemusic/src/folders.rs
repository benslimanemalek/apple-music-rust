//! The folders the account keeps its playlists in.

use std::collections::{HashMap, HashSet, VecDeque};

use am_core::PlaylistFolder;
use reqwest::Method;
use serde::Deserialize;

use crate::model::ResourceList;
use crate::{AppleClient, AppleError, Result};

/// The folder that holds everything which is in no other folder.
const ROOT: &str = "p.playlistsroot";

#[derive(Default, Deserialize)]
struct Child {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    attributes: ChildAttributes,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChildAttributes {
    name: String,
}

/// A playlist lives in one folder, the deepest one that lists it. Apple can
/// list it again in the folders above that one, and a page of children can
/// repeat one it already gave; either way it must be shown once, in its own
/// folder, or the same playlist turns up all over the library (#85).
fn keep_each_playlist_in_its_deepest_folder(folders: &mut [PlaylistFolder], depths: &[usize]) {
    let mut home: HashMap<String, usize> = HashMap::new();
    for (index, folder) in folders.iter().enumerate() {
        for id in &folder.playlists {
            let deeper = home
                .get(id.as_str())
                .is_none_or(|&kept| depths[index] > depths[kept]);
            if deeper {
                home.insert(id.clone(), index);
            }
        }
    }
    for (index, folder) in folders.iter_mut().enumerate() {
        let mut seen = HashSet::new();
        folder
            .playlists
            .retain(|id| home.get(id.as_str()) == Some(&index) && seen.insert(id.clone()));
    }
}

impl AppleClient {
    /// Every playlist folder of the signed-in account, a folder always before
    /// the ones inside it. Playlists at the top are not listed: they are the
    /// ones no folder has.
    pub async fn library_playlist_folders(&self) -> Result<Vec<PlaylistFolder>> {
        let mut folders: Vec<PlaylistFolder> = Vec::new();
        // How deep each folder sits, by its place in `folders`.
        let mut depths: Vec<usize> = Vec::new();
        let mut seen = HashSet::from([ROOT.to_string()]);
        // The folders still to open, by their place in `folders`; `None` is the root.
        let mut queue: VecDeque<Option<usize>> = VecDeque::from([None]);
        while let Some(index) = queue.pop_front() {
            let parent = index.map(|index| folders[index].id.clone());
            for child in self
                .folder_children(parent.as_deref().unwrap_or(ROOT))
                .await?
            {
                if child.kind == "library-playlist-folders" {
                    if seen.insert(child.id.clone()) {
                        queue.push_back(Some(folders.len()));
                        depths.push(index.map_or(0, |index| depths[index] + 1));
                        folders.push(PlaylistFolder {
                            id: child.id,
                            name: child.attributes.name,
                            parent: parent.clone(),
                            playlists: Vec::new(),
                        });
                    }
                } else if let Some(index) = index {
                    folders[index].playlists.push(child.id);
                }
            }
        }
        keep_each_playlist_in_its_deepest_folder(&mut folders, &depths);
        Ok(folders)
    }

    async fn folder_children(&self, folder: &str) -> Result<Vec<Child>> {
        let query = [("limit", "100".to_string())];
        let mut path = format!("/v1/me/library/playlist-folders/{folder}/children");
        let mut children = Vec::new();
        let mut seen = HashSet::new();
        while seen.insert(path.clone()) {
            let list: ResourceList<Child> =
                match self.request(Method::GET, &path, &query, true, None).await {
                    Ok(list) => list,
                    // Apple answers "not found" for a folder with nothing in it.
                    Err(AppleError::Rejected { status: 404, .. }) => break,
                    Err(error) => return Err(error),
                };
            children.extend(list.data);
            let Some(next) = list.next else { break };
            path = next;
        }
        Ok(children)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::{auth::Credentials, AppleClient, ClientConfig};

    async fn server(
        replies: Vec<(&'static str, String)>,
    ) -> (AppleClient, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test server");
        let address = listener.local_addr().expect("server address");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.expect("connection");
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.expect("request");
                requests.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            }
            requests
        });
        let client = AppleClient::new(ClientConfig {
            host: format!("http://{address}"),
            timeout: Duration::from_secs(2),
            ..ClientConfig::default()
        })
        .expect("client");
        client.set_credentials(Credentials::new("developer"));
        client.set_user_token("user");
        (client, handle)
    }

    #[tokio::test]
    async fn folders_are_read_down_to_the_last_one() {
        let root = r#"{"data": [
            {"id": "p.loose", "type": "library-playlists"},
            {"id": "p.rock", "type": "library-playlist-folders", "attributes": {"name": "Rock"}}
        ]}"#;
        let rock = r#"{"data": [{"id": "p.a", "type": "library-playlists"}],
            "next": "/v1/me/library/playlist-folders/p.rock/children?offset=1"}"#;
        let more = r#"{"data": [
            {"id": "p.old", "type": "library-playlist-folders", "attributes": {"name": "Old"}}
        ]}"#;
        let (client, handle) = server(vec![
            ("200 OK", root.to_string()),
            ("200 OK", rock.to_string()),
            ("200 OK", more.to_string()),
            // An empty folder.
            ("404 Not Found", String::new()),
        ])
        .await;

        let folders = client.library_playlist_folders().await.expect("folders");

        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].name, "Rock");
        assert_eq!(folders[0].parent, None);
        assert_eq!(folders[0].playlists, ["p.a"]);
        assert_eq!(folders[1].parent.as_deref(), Some("p.rock"));
        assert!(folders[1].playlists.is_empty());
        let requests = handle.await.expect("server task");
        assert!(requests[0]
            .starts_with("GET /v1/me/library/playlist-folders/p.playlistsroot/children?"));
        assert!(requests[3].starts_with("GET /v1/me/library/playlist-folders/p.old/children?"));
    }

    /// #85: a playlist in Decades/2000 was also listed by Decades, and the
    /// next page of Decades repeated it, so it showed up again and again.
    #[tokio::test]
    async fn a_playlist_is_kept_only_in_its_own_folder() {
        let root = r#"{"data": [
            {"id": "p.decades", "type": "library-playlist-folders",
             "attributes": {"name": "Decades"}}
        ]}"#;
        let decades = r#"{"data": [
            {"id": "p.2000", "type": "library-playlist-folders",
             "attributes": {"name": "2000"}},
            {"id": "p.a", "type": "library-playlists"},
            {"id": "p.b", "type": "library-playlists"}
        ], "next": "/v1/me/library/playlist-folders/p.decades/children?offset=3"}"#;
        let repeated = r#"{"data": [
            {"id": "p.a", "type": "library-playlists"},
            {"id": "p.b", "type": "library-playlists"}
        ]}"#;
        let two_thousands = r#"{"data": [
            {"id": "p.a", "type": "library-playlists"},
            {"id": "p.c", "type": "library-playlists"}
        ]}"#;
        let (client, _handle) = server(vec![
            ("200 OK", root.to_string()),
            ("200 OK", decades.to_string()),
            ("200 OK", repeated.to_string()),
            ("200 OK", two_thousands.to_string()),
        ])
        .await;

        let folders = client.library_playlist_folders().await.expect("folders");

        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].name, "Decades");
        assert_eq!(folders[0].playlists, ["p.b"]);
        assert_eq!(folders[1].name, "2000");
        assert_eq!(folders[1].parent.as_deref(), Some("p.decades"));
        assert_eq!(folders[1].playlists, ["p.a", "p.c"]);
    }
}
