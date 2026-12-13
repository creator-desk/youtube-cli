//! `youtube profiles list|add|rename|remove|adopt|leftovers`: the profiles (one
//! channel each) this install keeps. They take no `--profile`: they manage
//! profiles. The command itself is cli-common's; [`Host`] says where youtube
//! keeps a profile's things.
//!
//! A profile's sign-in and upload ledger are vault entries under its storage
//! name (`<storage name>/signin`, `<storage name>/upload/…`), and its channel
//! is in its config settings. A rename moves none of them. The profile that
//! adopted the sign-in kept before profiles existed (`profiles adopt <NAME>`)
//! keeps using that sign-in where it was: the vault entry [`vault::SIGNIN`],
//! the ledger under [`vault::UPLOAD_PREFIX`], and the config's top-level
//! `channel` until its next `auth login`. Nothing is moved, so no Keychain
//! dialog appears.

use pk_cli_auth::profile::Slot;
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::{ProfileRemoval, KEY_UNUSABLE};
use pk_cli_config::profile::command::{Change, DropEntry, ProfileHost, ProfilesCommand};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{DefaultHelp, Profiles, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::{CliError, CommonArgs};

use super::{ProfileUse, BIN};
use crate::config::Config;
use crate::vault::{self, Vault};

/// What the `profiles` command needs of this CLI.
pub struct Host<'a> {
    pub store: &'a ConfigStore,
    pub vault: &'a dyn Vault,
    pub lock: &'a RefreshLock,
    /// Where a note for the person goes (stderr in the binary).
    pub note: &'a dyn Fn(&str),
}

/// What an install keeps from before profiles.
enum Earlier {
    None,
    SignIn,
    /// No sign-in, but entries that can only be its upload ledger.
    Ledger,
    /// No sign-in, and entries that may be a profile's or the ledger's.
    Unknown,
}

impl Host<'_> {
    fn config(&self) -> Result<Config, CliError> {
        self.store.load()
    }

    /// What is kept from before profiles, by files alone. An entry's file
    /// does not say whose it is, so beside profiles' own entries a ledger
    /// with no sign-in is `Unknown`.
    fn earlier(&self) -> Result<Earlier, CliError> {
        if self.vault.contains(vault::SIGNIN)? {
            return Ok(Earlier::SignIn);
        }
        let profiles = self.config()?.profiles;
        if profiles.legacy_owner().is_some() {
            return Ok(Earlier::None);
        }
        let mut others = self.vault.count()?;
        others -= usize::from(self.vault.contains(vault::CLIENT_SECRET)?).min(others);
        for n in profiles.names() {
            let signin = ProfileUse::of(&profiles, n.clone())?.signin;
            others -= usize::from(self.vault.contains(&signin)?).min(others);
        }
        Ok(match others {
            0 => Earlier::None,
            _ if profiles.is_empty() => Earlier::Ledger,
            _ => Earlier::Unknown,
        })
    }

    /// Warn, before `profiles add`, of a sign-in or ledger from before
    /// profiles that no profile has adopted: a new profile has its own
    /// ledger, so it would post again what the earlier one records.
    fn unadopted_note(&self) -> Result<Option<String>, CliError> {
        if self.config()?.profiles.legacy_owner().is_some() {
            return Ok(None);
        }
        let what = match self.earlier()? {
            Earlier::SignIn => "a sign-in and its upload ledger",
            // Entries while there is no profile at all: their files do not say
            // whether they are from before profiles or of a lost config.
            Earlier::Ledger => {
                return Ok(Some(format!(
                    "note: the vault holds entries no profile of this config has. After a config \
                     was lost, `{BIN} profiles leftovers` lists them, and `{BIN} --profile <NAME> \
                     posts recover <STORAGE_NAME>` takes over the upload ledger that refuses a \
                     video posted before (README, \"A lost config\"). An upload ledger from before \
                     profiles is kept by `{BIN} profiles adopt <NAME>`, with a name not yet used"
                )))
            }
            // `Unknown`: an entry's file does not say whose it is, so a
            // ledger beside a profile's may be that profile's own, and a
            // note must not read the Keychain to find out.
            Earlier::None | Earlier::Unknown => return Ok(None),
        };
        Ok(Some(format!(
            "note: this install keeps {what} from before profiles, which no profile has adopted. \
             A new profile does not use them, so it would not refuse a video posted before. \
             `{BIN} profiles adopt <NAME>`, with a name not yet used, keeps them"
        )))
    }

    /// Say so when the vault holds files that do not decrypt: a removal cannot
    /// tell whose they are, so it leaves them.
    fn unreadable(&self, m: ProfileRemoval) {
        if m.unreadable > 0 {
            (self.note)(&format!(
                "note: the vault holds {} file(s) that do not decrypt, left as they are; they \
                 may belong to any profile. They are in {}, to delete there by hand",
                m.unreadable,
                self.vault.place()
            ));
        }
    }
}

impl ProfileHost for Host<'_> {
    type Help = DefaultHelp;

    fn bin(&self) -> &str {
        BIN
    }

    fn load(&self) -> Result<Profiles, CliError> {
        Ok(self.config()?.profiles)
    }

    fn save(&self, profiles: &Profiles) -> Result<(), CliError> {
        self.update(&mut |now| {
            *now = profiles.clone();
            Ok(())
        })
    }

    /// The profiles are in the config file every other command writes, so a
    /// change to them is its locked one, which keeps 0.1's file first.
    fn update(&self, change: Change<'_>) -> Result<(), CliError> {
        crate::config::update(self.store, |cfg| change(&mut cfg.profiles))
    }

    /// youtube keeps no browser profile: its sign-in opens the person's own
    /// browser.
    fn remove_data(&self, gone: &StoredProfile, drop_entry: DropEntry<'_>) -> Result<(), CliError> {
        let lost = std::cell::RefCell::new(None);
        let delete = || {
            let removed = match self.vault.names() {
                Ok(names) => {
                    let removed = self.vault.remove_owned(gone)?;
                    if gone.legacy_credential().is_some() {
                        // The ledger of the adopted sign-in, from before
                        // profiles.
                        for n in names {
                            if n.starts_with(vault::UPLOAD_PREFIX) {
                                self.vault.delete(&n)?;
                            }
                        }
                    }
                    removed
                }
                // With the key lost no file says whose ledger it is, and that
                // must not keep the profile. Its sign-in goes by its name.
                Err(e) if e.reason() == Some(KEY_UNUSABLE) => {
                    let signin = match Slot::for_profile(gone, "signin") {
                        Slot::Keychain(entry) => entry,
                        Slot::Vault(entry) => entry.own()?.to_string(),
                    };
                    let had = self.vault.delete(&signin)?;
                    lost.replace(Some(e.message().to_string()));
                    ProfileRemoval {
                        removed: usize::from(had),
                        unreadable: 0,
                    }
                }
                // The key was not given (denied, not answered, not reached):
                // the same command can do it all later.
                Err(e) => return Err(e),
            };
            if gone.legacy_credential().is_some() {
                // The channel recorded for the adopted sign-in.
                crate::config::update_dropping_copy(self.store, |cfg| {
                    cfg.channel = None;
                    Ok((true, ()))
                })?;
            }
            Ok(removed)
        };
        let removed = self.lock.forget_then(delete, drop_entry)?;
        self.unreadable(removed);
        if let Some(why) = lost.take() {
            // `leftovers` lists no ledger from before profiles.
            let later = match gone.legacy_credential() {
                Some(_) => format!(
                    "it is the one from before profiles: once the key reads again, `{BIN} \
                     profiles adopt <NAME>` and then `{BIN} profiles remove <NAME>` delete it"
                ),
                None => format!("`{BIN} profiles leftovers` lists it once the key reads again"),
            };
            (self.note)(&format!(
                "note: the profile and its sign-in are removed. Its upload ledger could not be \
                 told from the vault's other files and was left in {} ({why}); {later}",
                self.vault.place()
            ));
        }
        Ok(())
    }

    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        self.vault.leftovers(args, found)
    }

    fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        self.unreadable(self.lock.forget(|| self.vault.remove_leftover(left))?);
        Ok(())
    }

    /// `client/secret` and the earlier `upload/` ledger are kept outside any
    /// profile.
    fn reserved_names(&self) -> &[&str] {
        vault::RESERVED_PROFILES
    }

    /// The sign-in kept before profiles: the vault entry [`vault::SIGNIN`],
    /// or where it was when only its upload ledger is left (a logout before
    /// the upgrade), so adopting keeps the ledger. The sign-in is found by its
    /// file, reading no vault key, so nothing asks; so is a ledger while there
    /// are no profiles. Only a ledger beside other profiles' entries takes a
    /// read of the entries' names, which can ask once.
    fn legacy_credential(&self) -> Result<Option<String>, CliError> {
        let found = match self.earlier()? {
            Earlier::None => false,
            Earlier::SignIn | Earlier::Ledger => true,
            Earlier::Unknown => self
                .vault
                .names()?
                .iter()
                .any(|n| n.starts_with(vault::UPLOAD_PREFIX)),
        };
        Ok(found.then(|| vault::SIGNIN.to_string()))
    }
}

/// Run a `profiles` command.
pub fn run(cmd: &ProfilesCommand, host: &Host<'_>, common: &CommonArgs) -> Result<(), CliError> {
    // Looked for first, while any entries are still known to be the earlier
    // ones; said once the profile is there.
    let note = match cmd {
        ProfilesCommand::Add { .. } => host.unadopted_note()?,
        _ => None,
    };
    pk_cli_config::profile::command::run(cmd, host, common)?;
    if let Some(note) = note {
        (host.note)(&note);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::MemoryVault;
    use pk_cli_config::profile::ProfileName;
    use pk_cli_secrets::Secret;

    fn name(s: &str) -> ProfileName {
        ProfileName::parse(s).unwrap()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: ConfigStore,
        vault: MemoryVault,
        lock: RefreshLock,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(BIN)
            .with_override(Some(dir.path().join("config.json")))
            .with_lock_dir(dir.path());
        let lock = RefreshLock::at(dir.path().join("refresh.lock"));
        Fixture {
            _dir: dir,
            store,
            vault: MemoryVault::default(),
            lock,
        }
    }

    fn host(f: &Fixture) -> Host<'_> {
        Host {
            store: &f.store,
            vault: &f.vault,
            lock: &f.lock,
            note: &|_| {},
        }
    }

    fn put(v: &MemoryVault, n: &str) {
        v.write(n, &Secret::new(format!("value of {n}"))).unwrap();
    }

    fn load(f: &Fixture) -> Config {
        f.store.load().unwrap()
    }

    /// Where the profile `n` keeps its things.
    fn prof(f: &Fixture, n: &str) -> ProfileUse {
        ProfileUse::of(&load(f).profiles, name(n)).unwrap()
    }

    fn rename(f: &Fixture, from: &str, to: &str) -> Result<(), CliError> {
        let cmd = ProfilesCommand::Rename {
            from: from.into(),
            to: to.into(),
        };
        run(&cmd, &host(f), &quiet())
    }

    fn remove(f: &Fixture, n: &str) -> Result<(), CliError> {
        let cmd = ProfilesCommand::Remove {
            name: n.into(),
            force: true,
        };
        run(&cmd, &host(f), &quiet())
    }

    fn has(v: &MemoryVault, n: &str) -> bool {
        v.contains(n).unwrap()
    }

    #[test]
    fn the_earlier_sign_in_is_found_by_its_entry_without_the_key() {
        let f = fixture();
        assert_eq!(host(&f).legacy_credential().unwrap(), None);
        put(&f.vault, vault::CLIENT_SECRET);
        assert_eq!(host(&f).legacy_credential().unwrap(), None);
        put(&f.vault, vault::SIGNIN);
        assert_eq!(
            host(&f).legacy_credential().unwrap().as_deref(),
            Some("signin")
        );
    }

    const EARLIER: [&str; 6] = [
        "home/signin",
        "home/upload/aa",
        "old/signin",
        vault::SIGNIN,
        "upload/bb",
        vault::CLIENT_SECRET,
    ];

    /// A config as `json`, with the entries [`EARLIER`].
    fn written(json: &str) -> Fixture {
        let f = fixture();
        std::fs::write(f.store.path().unwrap(), json).unwrap();
        for n in EARLIER {
            put(&f.vault, n);
        }
        f
    }

    #[test]
    fn a_rename_moves_nothing() {
        let f = written(r#"{"profiles": {"home": {}, "old": {}}}"#);
        rename(&f, "home", "own").unwrap();
        assert_eq!(prof(&f, "own").signin, "home/signin");
        assert_eq!(prof(&f, "own").uploads, "home/upload/");
        let mut kept = EARLIER;
        kept.sort();
        assert_eq!(f.vault.names().unwrap(), kept);

        // A new profile under the earlier name has none of it.
        let add = ProfilesCommand::Add {
            name: "home".into(),
        };
        run(&add, &host(&f), &quiet()).unwrap();
        let home = prof(&f, "home");
        assert!(!has(&f.vault, &home.signin) && home.uploads != "home/upload/");
        let storage = home.stored.storage().as_str();
        assert_eq!(home.signin, format!("{storage}/signin"));
        assert_eq!(home.uploads, format!("{storage}/upload/"));
        // A taken name is refused, and changes nothing.
        assert_eq!(rename(&f, "home", "old").unwrap_err().exit_code(), 2);
        assert_eq!(prof(&f, "home"), home);
    }

    /// What 0.1 and the first builds with profiles wrote: the same entries,
    /// also after a rename, and the channel recorded for each.
    #[test]
    fn what_earlier_versions_wrote_keeps_working() {
        let f = written(include_str!("../../tests/fixtures/upgrade/config-0.1.json"));
        let adopt = ProfilesCommand::Adopt {
            name: "work".into(),
        };
        run(&adopt, &host(&f), &quiet()).unwrap();
        let check = |f: &Fixture, n: &str, signin: &str, uploads: &str, channel: &str| {
            let p = prof(f, n);
            assert_eq!((p.signin.as_str(), p.uploads.as_str()), (signin, uploads));
            let recorded = load(f).channel_of(&name(n)).unwrap().unwrap();
            assert_eq!(recorded.title, channel);
        };
        check(&f, "work", "signin", "upload/", "Earlier Channel");
        rename(&f, "work", "studio").unwrap();
        check(&f, "studio", "signin", "upload/", "Earlier Channel");

        let f = written(include_str!(
            "../../tests/fixtures/upgrade/config-profiles.json"
        ));
        let home = ("home/signin", "home/upload/", "Home Channel");
        check(&f, "work", "signin", "upload/", "Earlier Channel");
        check(&f, "home", home.0, home.1, home.2);
        rename(&f, "work", "studio").unwrap();
        rename(&f, "home", "own").unwrap();
        check(&f, "studio", "signin", "upload/", "Earlier Channel");
        check(&f, "own", home.0, home.1, home.2);
        let mut kept = EARLIER;
        kept.sort();
        assert_eq!(f.vault.names().unwrap(), kept);
    }

    #[test]
    fn remove_takes_the_profiles_entries_and_for_the_adopted_one_the_earlier() {
        let f = written(
            r#"{"channel": {"id": "a", "title": "a", "uploads": "a", "scopes": []}, "profiles": {
                "home": {}, "old": {}, "work": {"legacy_credential": "signin"}}}"#,
        );
        let copy = f.store.path().unwrap().with_extension("json.pre-profiles");
        std::fs::write(&copy, "{}").unwrap();
        rename(&f, "home", "own").unwrap();
        remove(&f, "own").unwrap();
        assert!(copy.exists());
        assert!(!has(&f.vault, "home/signin") && !has(&f.vault, "home/upload/aa"));
        assert!(has(&f.vault, vault::SIGNIN) && has(&f.vault, "upload/bb"));
        assert!(load(&f).channel.is_some());

        remove(&f, "work").unwrap();
        assert!(!has(&f.vault, vault::SIGNIN) && !has(&f.vault, "upload/bb"));
        assert!(load(&f).channel.is_none());
        // So does the copy of the earlier config, which names its channel.
        assert!(!copy.exists());
        // Another profile's sign-in and the shared client stay.
        assert!(has(&f.vault, "old/signin") && has(&f.vault, vault::CLIENT_SECRET));
    }

    /// A profile a config has under one of youtube's own names keeps working
    /// and can be renamed, but its removal would take the shared entries too.
    #[test]
    fn a_profile_stored_under_a_reserved_name_is_not_removed() {
        let f = written(r#"{"profiles": {"client": {}}}"#);
        rename(&f, "client", "work").unwrap();
        assert!(remove(&f, "work").is_err());
        assert!(has(&f.vault, vault::CLIENT_SECRET));
        assert!(load(&f).profiles.contains(&name("work")));
    }

    #[test]
    fn leftovers_are_listed_and_removed_without_the_shared_entries() {
        let f = written(r#"{"profiles": {"old": {}}}"#);
        let found = || {
            let mut found = Leftovers::new(BIN, &load(&f).profiles).unwrap();
            for n in vault::RESERVED_PROFILES {
                found.reserve(n);
            }
            host(&f)
                .leftovers(&LeftoversArgs::default(), &mut found)
                .unwrap();
            found.list().leftovers
        };
        let list = found();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (list[0].storage_name.as_str(), list[0].entries),
            ("home", 2)
        );
        let leftover = |n: &str| {
            let cmd = ProfilesCommand::Leftovers(LeftoversArgs {
                remove: Some(n.into()),
                force: true,
                ..LeftoversArgs::default()
            });
            run(&cmd, &host(&f), &quiet())
        };
        for n in ["client", "upload", "old"] {
            assert!(leftover(n).is_err(), "{n}");
        }
        leftover("home").unwrap();
        assert!(found().is_empty());
        assert_eq!(
            f.vault.names().unwrap(),
            [
                vault::CLIENT_SECRET,
                "old/signin",
                vault::SIGNIN,
                "upload/bb"
            ]
        );
    }

    /// The profile leaves the config before the lock is released, so a sign-in
    /// waiting for it finds the profile gone.
    #[test]
    fn a_remove_drops_the_profile_while_it_holds_the_lock() {
        let f = fixture();
        crate::config::update(&f.store, |c| Ok(c.profiles.add(name("home")))).unwrap();
        let gone = prof(&f, "home");
        put(&f.vault, &gone.signin);
        let held = std::cell::Cell::new(false);
        host(&f)
            .remove_data(&gone.stored, &|| {
                assert!(!has(&f.vault, &gone.signin));
                held.set(f.lock.try_hold(|| Ok(()))?.is_none());
                Ok(())
            })
            .unwrap();
        assert!(held.get());
    }

    /// With the vault's key lost no file says whose ledger it is. A removal
    /// still takes the profile and its sign-in, and says what it left.
    #[test]
    fn a_remove_needs_no_vault_key() {
        use pk_cli_auth::vault::{MemoryKeys, Vault as Sealed};
        let f = fixture();
        crate::config::update(&f.store, |c| {
            c.profiles.adopt_legacy(name("work"), vault::SIGNIN)?;
            c.profiles.add(name("home"));
            c.profiles.add(name("other"));
            Ok(())
        })
        .unwrap();
        let dir = f._dir.path().join("vault");
        let sealed = Sealed::new(MemoryKeys::new(), dir.clone());
        let [work, home, other] = ["work", "home", "other"].map(|n| prof(&f, n));
        for p in [&work, &home, &other] {
            for n in [p.signin.clone(), format!("{}aa", p.uploads)] {
                Vault::write(&sealed, &n, &Secret::new("v")).unwrap();
            }
        }
        // The same files, and a Keychain that holds no key for them.
        let lost = Sealed::new(MemoryKeys::new(), dir);
        Vault::names(&lost).unwrap_err();
        let notes = std::cell::RefCell::new(Vec::new());
        let note = |m: &str| notes.borrow_mut().push(m.to_string());
        let h = Host {
            store: &f.store,
            vault: &lost,
            lock: &f.lock,
            note: &note,
        };
        for n in ["work", "home"] {
            let cmd = ProfilesCommand::Remove {
                name: n.into(),
                force: true,
            };
            run(&cmd, &h, &quiet()).unwrap();
        }
        let left = load(&f).profiles;
        assert_eq!(left.names().collect::<Vec<_>>(), [&name("other")]);
        let there = |n: &str| Vault::contains(&sealed, n).unwrap();
        assert!(!there(&work.signin) && !there(&home.signin) && there(&other.signin));
        assert!(there(&format!("{}aa", home.uploads)));
        let notes = notes.take();
        assert_eq!(notes.len(), 2);
        // `leftovers` does not list the ledger from before profiles.
        assert!(notes[0].contains("profiles adopt"), "{}", notes[0]);
        assert!(notes[1].contains("profiles leftovers"), "{}", notes[1]);

        // As the first note says, once the key reads: that deletes it.
        let h = Host {
            vault: &sealed,
            ..h
        };
        for cmd in [
            ProfilesCommand::Adopt {
                name: "again".into(),
            },
            ProfilesCommand::Remove {
                name: "again".into(),
                force: true,
            },
        ] {
            run(&cmd, &h, &quiet()).unwrap();
        }
        assert!(!there("upload/aa"));
    }

    /// A key that was not given is not lost: denied, refused or not answered,
    /// or the Keychain not reached. The removal stops with nothing changed.
    #[test]
    fn a_remove_stops_when_the_key_is_not_given() {
        use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault as Sealed};
        use pk_cli_core::Reason;
        struct Refusing(CliError);
        impl KeyStore for Refusing {
            fn get(&self, _: &str) -> Result<Option<Secret>, CliError> {
                Err(self.0.clone())
            }
            fn set(&self, _: &str, _: &Secret) -> Result<(), CliError> {
                Err(self.0.clone())
            }
            fn delete(&self, _: &str) -> Result<bool, CliError> {
                Err(self.0.clone())
            }
        }
        for refused in [
            CliError::Keychain("denied".into()).because(Reason::KeyNotRead),
            CliError::Auth("not answered".into()).because(Reason::KeyNotRead),
            CliError::Upstream("not reached".into()).because(Reason::KeychainUnreachable),
        ] {
            let f = fixture();
            crate::config::update(&f.store, |c| {
                c.profiles.adopt_legacy(name("work"), vault::SIGNIN)?;
                c.profiles.add(name("home"));
                Ok(())
            })
            .unwrap();
            let dir = f._dir.path().join("vault");
            let sealed = Sealed::new(MemoryKeys::new(), dir.clone());
            let mut entries = Vec::new();
            for p in ["work", "home"].map(|n| prof(&f, n)) {
                entries.extend([p.signin, format!("{}aa", p.uploads)]);
            }
            for n in &entries {
                Vault::write(&sealed, n, &Secret::new("v")).unwrap();
            }
            let code = refused.exit_code();
            let asked = Sealed::new(Refusing(refused), dir);
            let h = Host {
                store: &f.store,
                vault: &asked,
                lock: &f.lock,
                note: &|m| panic!("{m}"),
            };
            for n in ["work", "home"] {
                let cmd = ProfilesCommand::Remove {
                    name: n.into(),
                    force: true,
                };
                assert_eq!(run(&cmd, &h, &quiet()).unwrap_err().exit_code(), code);
            }
            assert_eq!(load(&f).profiles.names().count(), 2);
            for n in &entries {
                assert!(Vault::contains(&sealed, n).unwrap(), "{n}");
            }
        }
    }

    /// A vault that fails once: on the delete of one entry.
    struct Flaky {
        inner: MemoryVault,
        fail_delete: std::sync::Mutex<Option<String>>,
    }

    impl Flaky {
        fn new() -> Self {
            Flaky {
                inner: MemoryVault::default(),
                fail_delete: std::sync::Mutex::new(None),
            }
        }
    }

    fn injected() -> CliError {
        CliError::Other("injected failure".into())
    }

    impl Vault for Flaky {
        fn read(&self, name: &str) -> Result<Option<Secret>, CliError> {
            self.inner.read(name)
        }
        fn write(&self, name: &str, value: &Secret) -> Result<(), CliError> {
            self.inner.write(name, value)
        }
        fn delete(&self, name: &str) -> Result<bool, CliError> {
            let mut fail = self.fail_delete.lock().unwrap();
            if fail.as_deref() == Some(name) {
                *fail = None;
                return Err(injected());
            }
            self.inner.delete(name)
        }
        fn names(&self) -> Result<Vec<String>, CliError> {
            self.inner.names()
        }
        fn contains(&self, name: &str) -> Result<bool, CliError> {
            self.inner.contains(name)
        }
        fn count(&self) -> Result<usize, CliError> {
            self.inner.count()
        }
        fn clear_if_empty(&self) -> Result<bool, CliError> {
            self.inner.clear_if_empty()
        }
        fn place(&self) -> String {
            self.inner.place()
        }
        fn remove_owned(&self, gone: &StoredProfile) -> Result<ProfileRemoval, CliError> {
            self.inner.remove_owned(gone)
        }
        fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
            self.inner.leftovers(args, found)
        }
        fn remove_leftover(&self, left: &Leftover) -> Result<ProfileRemoval, CliError> {
            self.inner.remove_leftover(left)
        }
    }

    fn quiet() -> CommonArgs {
        CommonArgs {
            quiet: true,
            ..CommonArgs::default()
        }
    }

    #[test]
    fn a_remove_that_fails_partway_is_finished_by_running_it_again() {
        let f = fixture();
        let flaky = Flaky::new();
        for n in [vault::SIGNIN, "upload/aa", "upload/bb", "home/signin"] {
            flaky.write(n, &Secret::new("v")).unwrap();
        }
        let mut cfg = Config {
            channel: Some(crate::config::Channel::default()),
            ..Config::default()
        };
        cfg.profiles
            .adopt_legacy(name("work"), vault::SIGNIN)
            .unwrap();
        cfg.profiles.add_keyed_by_name(name("home"));
        f.store.save(&cfg).unwrap();
        let h = Host {
            store: &f.store,
            vault: &flaky,
            lock: &f.lock,
            note: &|_| {},
        };
        let remove = ProfilesCommand::Remove {
            name: "work".into(),
            force: true,
        };
        // Fails after the sign-in went, before the ledger did.
        *flaky.fail_delete.lock().unwrap() = Some("upload/bb".into());
        assert!(run(&remove, &h, &quiet()).is_err());
        assert!(!flaky.contains(vault::SIGNIN).unwrap());
        assert!(f
            .store
            .load::<Config>()
            .unwrap()
            .profiles
            .contains(&name("work")));
        // The same command again finishes it: what is gone already counts.
        run(&remove, &h, &quiet()).unwrap();
        assert_eq!(flaky.names().unwrap(), ["home/signin"]);
        let cfg: Config = f.store.load().unwrap();
        assert!(!cfg.profiles.contains(&name("work")) && cfg.channel.is_none());
    }

    /// The notes `profiles add home` prints over `entries`.
    fn notes_on_add(entries: &[&str], adopted: bool) -> Vec<String> {
        let f = fixture();
        for n in entries {
            put(&f.vault, n);
        }
        if adopted {
            crate::config::update(&f.store, |c| {
                c.profiles.adopt_legacy(name("work"), vault::SIGNIN)
            })
            .unwrap();
        }
        let notes = std::cell::RefCell::new(Vec::new());
        let note = |m: &str| notes.borrow_mut().push(m.to_string());
        let h = Host {
            note: &note,
            ..host(&f)
        };
        let add = ProfilesCommand::Add {
            name: "home".into(),
        };
        run(&add, &h, &quiet()).unwrap();
        notes.into_inner()
    }

    #[test]
    fn add_says_so_when_nothing_has_adopted_the_earlier_sign_in_or_ledger() {
        let client = vault::CLIENT_SECRET;
        for (entries, what) in [
            (&[client, vault::SIGNIN, "upload/aa"][..], "a sign-in"),
            (&[client, "upload/aa"][..], "an upload ledger"),
        ] {
            let notes = notes_on_add(entries, false);
            assert_eq!(notes.len(), 1, "{what}");
            let note = notes[0].to_lowercase();
            assert!(note.contains(what) && note.contains("youtube profiles adopt"));
        }
        // With no profile at all the entries may be a lost config's.
        let notes = notes_on_add(&[client, "gone/signin", "gone/upload/aa"], false);
        assert!(notes[0].contains("posts recover") && notes[0].contains("A lost config"));
        assert!(notes_on_add(&[client], false).is_empty());
        assert!(notes_on_add(&[client, vault::SIGNIN, "upload/aa"], true).is_empty());
    }

    #[test]
    fn a_ledger_left_by_a_logout_before_profiles_can_be_adopted() {
        let f = fixture();
        put(&f.vault, "upload/aa");
        let h = host(&f);
        assert_eq!(h.legacy_credential().unwrap().as_deref(), Some("signin"));
        // Beside another profile's entries too.
        crate::config::update(&f.store, |c| Ok(c.profiles.add_keyed_by_name(name("home"))))
            .unwrap();
        put(&f.vault, "home/signin");
        assert_eq!(h.legacy_credential().unwrap().as_deref(), Some("signin"));
        f.vault.delete("upload/aa").unwrap();
        put(&f.vault, "home/upload/aa");
        assert_eq!(h.legacy_credential().unwrap(), None);
    }

    #[test]
    fn names_that_share_a_vault_prefix_are_refused() {
        for cmd in [
            ProfilesCommand::Add {
                name: "client".into(),
            },
            ProfilesCommand::Adopt {
                name: "upload".into(),
            },
            ProfilesCommand::Rename {
                from: "work".into(),
                to: "client".into(),
            },
        ] {
            let f = fixture();
            put(&f.vault, vault::SIGNIN);
            crate::config::update(&f.store, |c| Ok(c.profiles.add(name("work")))).unwrap();
            let e = run(&cmd, &host(&f), &quiet()).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert_eq!(load(&f).profiles.names().count(), 1);
        }
    }
}
