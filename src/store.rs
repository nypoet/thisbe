//! Thisbe's own folder on this machine.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use iroh::SecretKey;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::approval::{Approver, Owner, Purpose, Signed, from_hex, to_hex};
use crate::computers::{self, Lists};
use crate::settings::Settings;
use crate::{notes, passkeys};

const SETTINGS: &str = "settings.json";
const MACHINE_KEY: &str = "machine.key";

/// The settings are one signed whole, so an older copy of one part can't be mixed in.
#[derive(Serialize, Deserialize)]
struct SettingsFile {
    owner: Owner,
    approved: Signed,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Store { dir: dir.into() }
    }

    /// `THISBE_HOME`, or the system's usual place for application data.
    pub fn default_dir() -> Result<PathBuf> {
        if let Some(dir) = std::env::var_os("THISBE_HOME").filter(|d| !d.is_empty()) {
            return Ok(dir.into());
        }
        let dirs = directories::ProjectDirs::from("", "", "thisbe")
            .context("could not find your home folder; set THISBE_HOME")?;
        Ok(dirs.data_local_dir().to_path_buf())
    }

    pub fn is_set_up(&self) -> bool {
        self.dir.join(SETTINGS).exists()
    }

    pub fn set_up(&self, name: &str, password: &str) -> Result<()> {
        let _lock = self.lock("settings")?;
        ensure!(
            !self.is_set_up(),
            "Thisbe is already set up in {}",
            self.dir.display()
        );
        ensure!(
            !self.dir.join("person.json").exists(),
            "{} is from an earlier test version; delete that folder and run setup again",
            self.dir.display()
        );
        let settings = Settings::new(name)?;
        let (owner, approver) = Owner::create(password)?;
        self.save_first(&SecretKey::generate(), &owner, &approver, &settings)
    }

    /// Sets this computer up like another one of the same person, with its approval password.
    pub(crate) fn set_up_like(
        &self,
        machine: &SecretKey,
        owner: &Owner,
        approver: &Approver,
        settings: &Settings,
    ) -> Result<()> {
        let _lock = self.lock("settings")?;
        ensure!(!self.is_set_up(), "Thisbe was set up here meanwhile");
        self.save_first(machine, owner, approver, settings)
    }

    fn save_first(
        &self,
        machine: &SecretKey,
        owner: &Owner,
        approver: &Approver,
        settings: &Settings,
    ) -> Result<()> {
        let key = Zeroizing::new(to_hex(&machine.to_bytes()));
        self.write_bytes(Path::new(MACHINE_KEY), key.as_bytes())?;
        self.save(owner, approver, settings)
    }

    pub fn owner(&self) -> Result<Owner> {
        Ok(self.settings_file()?.owner)
    }

    /// The settings, only if they are exactly what the person approved here, with what they approved on
    /// their other computers since: computers that were added, renamed or taken away.
    pub fn settings(&self) -> Result<Settings> {
        let mut settings = self.settings_as_saved()?;
        computers::drop_removed(self, &mut settings)?;
        computers::catch_up(self, &mut settings)?;
        Ok(settings)
    }

    /// Like [`Store::settings`], but still with computers that their owner took away since.
    pub(crate) fn settings_as_saved(&self) -> Result<Settings> {
        let file = self.settings_file()?;
        let refusing = || format!("refusing to use {}", self.dir.join(SETTINGS).display());
        let mut settings: Settings = file
            .owner
            .open(Purpose::Settings, &file.approved)
            .with_context(refusing)?;
        let machine = self.machine_key()?.public();
        // Settings from older versions don't say it.
        ensure!(
            *settings.machine.get_or_insert(machine) == machine,
            "{}: these are the settings of another computer",
            refusing()
        );
        Ok(settings)
    }

    pub fn save(&self, owner: &Owner, approver: &Approver, settings: &Settings) -> Result<()> {
        let mut settings = settings.clone();
        settings.machine = Some(self.machine_key()?.public());
        settings.lists = Lists::new(&settings, approver)?;
        let approved = approver.sign(Purpose::Settings, &settings)?;
        self.write(
            Path::new(SETTINGS),
            &SettingsFile {
                owner: owner.clone(),
                approved,
            },
        )?;
        computers::settled(self)
    }

    /// Changes the settings as they are now, unless the password was changed since it was entered.
    pub fn change<T>(
        &self,
        owner: &Owner,
        approver: &Approver,
        edit: impl FnOnce(&mut Settings) -> Result<T>,
    ) -> Result<T> {
        let _lock = self.lock("settings")?;
        ensure!(
            self.owner()?.public_key() == owner.public_key(),
            "the approval password changed meanwhile; try again"
        );
        let mut settings = self.settings()?;
        let result = edit(&mut settings)?;
        self.save(owner, approver, &settings)?;
        Ok(result)
    }

    /// Checks the approval password. If it was changed on another computer of the person, the new one is
    /// taken over here once they type it.
    pub fn unlock(&self, password: &str) -> Result<(Owner, Approver)> {
        let owner = self.owner()?;
        let wrong = match owner.unlock(password) {
            Ok(approver) => return Ok((owner, approver)),
            Err(error) => error,
        };
        for (new, changes) in computers::newer_passwords(self, &self.settings()?)? {
            if let Ok(approver) = new.unlock(password) {
                self.replace_key(&owner, &new, &approver, |settings| {
                    settings.key_changes.extend(changes);
                    Ok(())
                })?;
                return Ok((new, approver));
            }
        }
        Err(wrong)
    }

    /// Passkeys have to be added again afterwards, because they hold the old key.
    pub fn change_password(&self, old: &str, new: &str) -> Result<()> {
        let (owner, approver) = self.unlock(old)?;
        let (new_owner, new_approver) = Owner::create(new)?;
        self.replace_key(&owner, &new_owner, &new_approver, |settings| {
            settings.change_key(&owner, &approver, &new_owner)
        })
    }

    /// From now on, the approval password here is that of another computer of the person. The people they
    /// connected with there are connected here too.
    pub fn use_password_of(
        &self,
        owner: &Owner,
        approver: &Approver,
        computer: &str,
        password: &str,
    ) -> Result<()> {
        let theirs = computers::owner_of(self, &self.settings()?, computer)?;
        let new_approver = (theirs.unlock(password))
            .with_context(|| format!("that is not the approval password of {computer:?}"))?;
        self.replace_key(owner, &theirs, &new_approver, |settings| {
            settings.change_key(owner, approver, &theirs)?;
            computers::accept_all_from_own(self, settings)
        })
    }

    fn replace_key(
        &self,
        old: &Owner,
        new: &Owner,
        approver: &Approver,
        edit: impl FnOnce(&mut Settings) -> Result<()>,
    ) -> Result<()> {
        let _lock = self.lock("settings")?;
        ensure!(
            self.owner()?.public_key() == old.public_key(),
            "the approval password changed meanwhile; try again"
        );
        let mut settings = self.settings()?;
        edit(&mut settings)?;
        self.save(new, approver, &settings)?;
        passkeys::remove_all(self)?;
        notes::sign_again(self, &settings, approver)
            .context("the password was changed, but your notes were not signed again; change it once more")
    }

    pub fn machine_key(&self) -> Result<SecretKey> {
        let text = Zeroizing::new(
            fs::read_to_string(self.dir.join(MACHINE_KEY)).context("could not read this machine's key")?,
        );
        let bytes: [u8; 32] = from_hex(text.trim())?
            .try_into()
            .map_err(|_| anyhow::anyhow!("this machine's key is damaged"))?;
        Ok(SecretKey::from_bytes(&bytes))
    }

    fn settings_file(&self) -> Result<SettingsFile> {
        ensure!(self.is_set_up(), "Thisbe is not set up yet; run `thisbe`");
        self.read(Path::new(SETTINGS))?
            .context("the settings file is missing")
    }

    pub(crate) fn path(&self, file: impl AsRef<Path>) -> PathBuf {
        self.dir.join(file)
    }

    /// Holds a named lock until the returned file is dropped.
    pub fn lock(&self, name: &str) -> Result<File> {
        let file = self.lock_file(name)?;
        file.lock()?;
        Ok(file)
    }

    /// Like [`Store::lock`], but returns `None` if something else holds the lock.
    pub(crate) fn try_lock(&self, name: &str) -> Result<Option<File>> {
        let file = self.lock_file(name)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lock_file(&self, name: &str) -> Result<File> {
        create_private_dir(&self.dir)?;
        let path = self.dir.join(format!("{name}.lock"));
        let mut options = File::options();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok(options.open(path)?)
    }

    /// `None` if there is no such file.
    pub(crate) fn read<T: DeserializeOwned>(&self, file: &Path) -> Result<Option<T>> {
        let path = self.dir.join(file);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("could not read {}", path.display())),
        };
        serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("could not understand {}", path.display()))
    }

    pub(crate) fn write<T: Serialize>(&self, file: &Path, content: &T) -> Result<()> {
        self.write_bytes(file, &serde_json::to_vec_pretty(content)?)
    }

    /// Writes a private temporary file and moves it into place, so a crash never leaves half a file.
    pub(crate) fn write_bytes(&self, file: &Path, content: &[u8]) -> Result<()> {
        let path = self.dir.join(file);
        let folder = path.parent().expect("a file in our folder has a parent");
        create_private_dir(&self.dir)?;
        create_private_dir(folder)?;
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        temp.write_all(content)?;
        temp.as_file().sync_all()?;
        // Windows can't replace a file while another process is reading it, so try for a moment.
        for _ in 0..20 {
            match temp.persist(&path) {
                Ok(_) => return Ok(()),
                Err(error) if cfg!(windows) && error.error.kind() == ErrorKind::PermissionDenied => {
                    temp = error.file;
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(error.error).with_context(|| format!("could not save {}", path.display()));
                }
            }
        }
        anyhow::bail!(
            "could not save {}, because another program is using it",
            path.display()
        )
    }
}

/// Seconds since 1970.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn create_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
