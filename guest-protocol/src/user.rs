//! Who an image's `User` is. The guest agent runs processes as them and
//! qarax-node checks that an image has them, so both look them up here, the
//! way container runtimes do.

/// A user processes run as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    /// The supplementary groups.
    pub groups: Vec<u32>,
    pub home: String,
}

impl User {
    /// The user `spec` names: `user`, `uid`, `user:group` or `uid:gid`, with
    /// the image's /etc/passwd and /etc/group as `passwd` and `group`. A
    /// number is always an id, and needs no entry: a uid without one has
    /// group 0 and / for its home. The supplementary groups are those that
    /// list the user, unless `spec` names a group.
    pub fn resolve(spec: &str, passwd: &str, group: &str) -> Result<User, String> {
        let (user_spec, group_spec) = spec.split_once(':').unwrap_or((spec, ""));
        let uid = id(user_spec);
        let entry = passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _, entry_uid, gid, _, home, ..] = fields[..] else {
                return None;
            };
            let user = User {
                uid: id(entry_uid)?,
                gid: id(gid)?,
                groups: Vec::new(),
                home: if home.is_empty() { "/" } else { home }.to_string(),
            };
            uid.map_or(name == user_spec, |uid| uid == user.uid)
                .then_some((name, user))
        });
        let (name, mut user) = match (entry, uid) {
            (Some((name, user)), _) => (Some(name), user),
            (None, Some(uid)) => {
                let user = User {
                    uid,
                    gid: 0,
                    groups: Vec::new(),
                    home: "/".to_string(),
                };
                (None, user)
            }
            (None, None) => {
                return Err(format!("no user {user_spec:?} in the image's /etc/passwd"));
            }
        };

        let mut groups = group.lines().filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _, gid, members] = fields[..] else {
                return None;
            };
            Some((name, id(gid)?, members))
        });
        if group_spec.is_empty() {
            user.groups = groups
                .filter(|(_, _, members)| members.split(',').any(|member| Some(member) == name))
                .map(|(_, gid, _)| gid)
                .collect();
        } else {
            user.gid = id(group_spec)
                .or_else(|| {
                    groups
                        .find(|(name, _, _)| *name == group_spec)
                        .map(|(_, gid, _)| gid)
                })
                .ok_or_else(|| format!("no group {group_spec:?} in the image's /etc/group"))?;
        }
        Ok(user)
    }
}

/// `text` as a uid or gid.
fn id(text: &str) -> Option<u32> {
    text.parse().ok().filter(|id| *id <= i32::MAX as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
        # not an entry\n\
        app:x:1234:2345:App:/home/app:/bin/sh\n\
        77:x:1235:2345::/home/numeric:/bin/sh\n\
        homeless:x:1236:2345:::/bin/sh\n";
    const GROUP: &str = "root:x:0:root\n\
        app:x:2345:\n\
        extra:x:3456:other,app\n\
        apps:x:3457:application\n";

    #[test]
    fn a_user_is_found_as_container_runtimes_find_it() {
        for (spec, uid, gid, groups, home) in [
            ("app", 1234, 2345, vec![3456], "/home/app"),
            ("1234", 1234, 2345, vec![3456], "/home/app"),
            ("root", 0, 0, vec![0], "/root"),
            // A group named with the user takes the place of all of theirs.
            ("app:extra", 1234, 3456, vec![], "/home/app"),
            ("app:99", 1234, 99, vec![], "/home/app"),
            // A number is an id, even one that is another user's name.
            ("77", 77, 0, vec![], "/"),
            ("4321:app", 4321, 2345, vec![], "/"),
            ("homeless", 1236, 2345, vec![], "/"),
        ] {
            let user = User {
                uid,
                gid,
                groups,
                home: home.to_string(),
            };
            assert_eq!(User::resolve(spec, PASSWD, GROUP), Ok(user), "{spec}");
        }
    }

    #[test]
    fn a_name_the_image_lacks_is_an_error_and_an_id_is_not() {
        assert!(
            User::resolve("nobody", PASSWD, GROUP)
                .unwrap_err()
                .contains("nobody")
        );
        assert!(
            User::resolve("app:staff", PASSWD, GROUP)
                .unwrap_err()
                .contains("staff")
        );
        // As in an image from scratch, which has neither file.
        assert!(User::resolve("root", "", "").is_err());
        assert_eq!(User::resolve("0", "", "").unwrap().home, "/");
    }
}
