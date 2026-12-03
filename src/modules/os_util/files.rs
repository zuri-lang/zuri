//! Filesystem calls that a file server needs and `file()` does not
//! offer: `stat` with sub-second times and a choice about following
//! symbolic links, setting times the same way, the space left on a
//! filesystem, hard links, forcing a file's data to disk, and the names
//! behind user and group ids.

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::builtins::enforce::ArgType;
use crate::vm::object::ZuriContext;
use crate::vm::value::Value;
use crate::{enforce_arg_count, enforce_arg_range, enforce_arg_type};

fn make_dict(ctx: &mut ZuriContext, pairs: Vec<(&str, Value)>) -> Value {
  let mut entries = Vec::with_capacity(pairs.len());
  for (key, value) in pairs {
    let key = ctx.heap().alloc_string(key);
    entries.push((key, value));
  }
  ctx.heap().alloc_dict(entries)
}

fn optional_bool(ctx: &ZuriContext, idx: usize, default: bool) -> bool {
  match ctx.args.get(idx) {
    Some(v) if v.is_bool() => v.as_bool(),
    _ => default,
  }
}

fn seconds_of(time: std::io::Result<SystemTime>) -> Value {
  match time {
    Ok(time) => match time.duration_since(UNIX_EPOCH) {
      Ok(since) => Value::number(since.as_secs_f64()),
      Err(before) => Value::number(-before.duration().as_secs_f64()),
    },
    Err(_) => Value::nil(),
  }
}

#[cfg(windows)]
fn system_time(seconds: f64) -> SystemTime {
  use std::time::Duration;

  if seconds >= 0.0 {
    UNIX_EPOCH + Duration::from_secs_f64(seconds)
  } else {
    UNIX_EPOCH - Duration::from_secs_f64(-seconds)
  }
}

/// `stat(path, follow)`: what is known about a path, with times as
/// seconds since the epoch, fractions included. `follow = false` reports
/// on a symbolic link itself.
pub fn stat_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 1, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let path = ctx.args[0].as_str().to_string();
  let follow = optional_bool(ctx, 1, true);
  let meta = if follow {
    fs::metadata(&path)
  } else {
    fs::symlink_metadata(&path)
  }
  .map_err(|e| format!("stat(): {}: {}", path, e))?;

  let kind = kind_of(&meta);
  let kind = ctx.heap().alloc_string(kind);
  let mut pairs = vec![
    ("type", kind),
    ("size", Value::number(meta.len() as f64)),
    ("mtime", seconds_of(meta.modified())),
    ("atime", seconds_of(meta.accessed())),
    ("birthtime", seconds_of(meta.created())),
  ];

  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;

    pairs.push(("mode", Value::number(meta.mode() as f64)));
    pairs.push(("uid", Value::number(meta.uid() as f64)));
    pairs.push(("gid", Value::number(meta.gid() as f64)));
    pairs.push(("nlink", Value::number(meta.nlink() as f64)));
    pairs.push(("dev", Value::number(meta.dev() as f64)));
    pairs.push(("ino", Value::number(meta.ino() as f64)));
    pairs.push((
      "ctime",
      Value::number(meta.ctime() as f64 + meta.ctime_nsec() as f64 / 1e9),
    ));
  }

  #[cfg(not(unix))]
  {
    let type_bits = if meta.is_dir() {
      0o040000
    } else if meta.file_type().is_symlink() {
      0o120000
    } else {
      0o100000
    };
    let permission = match (meta.permissions().readonly(), meta.is_dir()) {
      (true, true) => 0o555,
      (true, false) => 0o444,
      (false, true) => 0o777,
      (false, false) => 0o666,
    };
    pairs.push(("mode", Value::number((type_bits | permission) as f64)));
    pairs.push(("uid", Value::number(0.0)));
    pairs.push(("gid", Value::number(0.0)));
    pairs.push(("nlink", Value::number(1.0)));
    pairs.push(("dev", Value::number(0.0)));
    pairs.push(("ino", Value::number(0.0)));
    pairs.push(("ctime", seconds_of(meta.created())));
  }

  Ok(make_dict(ctx, pairs))
}

fn kind_of(meta: &fs::Metadata) -> &'static str {
  let file_type = meta.file_type();

  if file_type.is_symlink() {
    return "link";
  }
  if file_type.is_dir() {
    return "dir";
  }
  if file_type.is_file() {
    return "file";
  }

  #[cfg(unix)]
  {
    use std::os::unix::fs::FileTypeExt;

    if file_type.is_fifo() {
      return "fifo";
    }
    if file_type.is_socket() {
      return "socket";
    }
    if file_type.is_block_device() {
      return "block";
    }
    if file_type.is_char_device() {
      return "char";
    }
  }

  "other"
}

/// `set_times(path, atime, mtime, follow)`: sets both times to the
/// nearest nanosecond the filesystem keeps. `follow = false` changes a
/// symbolic link itself.
pub fn set_times_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_range!(ctx, 3, 4);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::Number);
  enforce_arg_type!(ctx, 2, ArgType::Number);

  let path = ctx.args[0].as_str().to_string();
  let atime = ctx.args[1].as_number();
  let mtime = ctx.args[2].as_number();
  let follow = optional_bool(ctx, 3, true);

  set_times(&path, atime, mtime, follow).map_err(|e| format!("set_times(): {}: {}", path, e))?;
  Ok(Value::nil())
}

#[cfg(unix)]
fn set_times(path: &str, atime: f64, mtime: f64, follow: bool) -> std::io::Result<()> {
  use std::ffi::CString;

  let spec = |seconds: f64| {
    let whole = seconds.floor();
    libc::timespec {
      tv_sec: whole as _,
      tv_nsec: ((seconds - whole) * 1e9) as _,
    }
  };
  let times = [spec(atime), spec(mtime)];
  let c_path = CString::new(path)
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL"))?;
  let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };

  let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) };
  if rc != 0 {
    return Err(std::io::Error::last_os_error());
  }
  Ok(())
}

#[cfg(windows)]
fn set_times(path: &str, atime: f64, mtime: f64, follow: bool) -> std::io::Result<()> {
  use std::os::windows::fs::OpenOptionsExt;

  // FILE_WRITE_ATTRIBUTES, and the flags that let a directory or a link
  // itself be opened.
  const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
  const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
  const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

  let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
  if !follow {
    flags |= FILE_FLAG_OPEN_REPARSE_POINT;
  }

  let file = fs::OpenOptions::new()
    .access_mode(FILE_WRITE_ATTRIBUTES)
    .custom_flags(flags)
    .open(path)?;
  let times = fs::FileTimes::new()
    .set_accessed(system_time(atime))
    .set_modified(system_time(mtime));
  file.set_times(times)
}

#[cfg(not(any(unix, windows)))]
fn set_times(_path: &str, _atime: f64, _mtime: f64, _follow: bool) -> std::io::Result<()> {
  Err(std::io::Error::new(
    std::io::ErrorKind::Unsupported,
    "not supported on this platform",
  ))
}

/// `disk_usage(path)`: the size of the filesystem holding `path` and the
/// space left on it, in bytes, with the `statvfs` fields where the
/// platform has them.
pub fn disk_usage_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let path = ctx.args[0].as_str().to_string();
  let pairs = disk_usage(&path).map_err(|e| format!("disk_usage(): {}: {}", path, e))?;
  let pairs = pairs
    .into_iter()
    .map(|(name, number)| (name, Value::number(number)))
    .collect();

  Ok(make_dict(ctx, pairs))
}

#[cfg(unix)]
fn disk_usage(path: &str) -> std::io::Result<Vec<(&'static str, f64)>> {
  use std::ffi::CString;

  let c_path = CString::new(path)
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL"))?;
  let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
  if unsafe { libc::statvfs(c_path.as_ptr(), &mut info) } != 0 {
    return Err(std::io::Error::last_os_error());
  }

  let fragment = info.f_frsize as f64;
  Ok(vec![
    ("total", info.f_blocks as f64 * fragment),
    ("free", info.f_bfree as f64 * fragment),
    ("available", info.f_bavail as f64 * fragment),
    ("block_size", info.f_bsize as f64),
    ("fragment_size", fragment),
    ("blocks", info.f_blocks as f64),
    ("blocks_free", info.f_bfree as f64),
    ("blocks_available", info.f_bavail as f64),
    ("files", info.f_files as f64),
    ("files_free", info.f_ffree as f64),
    ("files_available", info.f_favail as f64),
    ("fsid", info.f_fsid as f64),
    ("flags", info.f_flag as f64),
    ("name_max", info.f_namemax as f64),
  ])
}

#[cfg(windows)]
fn disk_usage(path: &str) -> std::io::Result<Vec<(&'static str, f64)>> {
  use std::os::windows::ffi::OsStrExt;
  use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

  let wide: Vec<u16> = std::ffi::OsStr::new(path)
    .encode_wide()
    .chain(std::iter::once(0))
    .collect();
  let mut available: u64 = 0;
  let mut total: u64 = 0;
  let mut free: u64 = 0;
  let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
  if ok == 0 {
    return Err(std::io::Error::last_os_error());
  }

  let block = 4096.0;
  Ok(vec![
    ("total", total as f64),
    ("free", free as f64),
    ("available", available as f64),
    ("block_size", block),
    ("fragment_size", block),
    ("blocks", (total as f64 / block).floor()),
    ("blocks_free", (free as f64 / block).floor()),
    ("blocks_available", (available as f64 / block).floor()),
    ("files", 0.0),
    ("files_free", 0.0),
    ("files_available", 0.0),
    ("fsid", 0.0),
    ("flags", 0.0),
    ("name_max", 255.0),
  ])
}

#[cfg(not(any(unix, windows)))]
fn disk_usage(_path: &str) -> std::io::Result<Vec<(&'static str, f64)>> {
  Err(std::io::Error::new(
    std::io::ErrorKind::Unsupported,
    "not supported on this platform",
  ))
}

/// `link(existing, new)`: a hard link.
pub fn link_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 2);
  enforce_arg_type!(ctx, 0, ArgType::String);
  enforce_arg_type!(ctx, 1, ArgType::String);

  let existing = ctx.args[0].as_str().to_string();
  let new = ctx.args[1].as_str().to_string();
  fs::hard_link(&existing, &new).map_err(|e| format!("link(): {}: {}", new, e))?;
  Ok(Value::nil())
}

/// `sync_file(path)`: waits until the file's data and metadata have
/// reached the disk.
pub fn sync_file_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  let path = ctx.args[0].as_str().to_string();
  // Windows flushes a file only through a handle that can write it.
  let file = if cfg!(windows) {
    fs::OpenOptions::new().write(true).open(&path)
  } else {
    fs::File::open(&path)
  }
  .map_err(|e| format!("sync_file(): {}: {}", path, e))?;
  file
    .sync_all()
    .map_err(|e| format!("sync_file(): {}: {}", path, e))?;
  Ok(Value::nil())
}

/// `user_name(uid)`, `group_name(gid)`: the name, or `nil` when the id has
/// none or the platform has no such ids.
pub fn user_name_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Number);

  match account_name(ctx.args[0].as_number() as u32, false) {
    Some(name) => Ok(ctx.heap().alloc_string(name)),
    None => Ok(Value::nil()),
  }
}

pub fn group_name_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::Number);

  match account_name(ctx.args[0].as_number() as u32, true) {
    Some(name) => Ok(ctx.heap().alloc_string(name)),
    None => Ok(Value::nil()),
  }
}

/// `user_id(name)`, `group_id(name)`: the id, or `nil` when there is no
/// such name.
pub fn user_id_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  match account_id(ctx.args[0].as_str(), false) {
    Some(id) => Ok(Value::number(id as f64)),
    None => Ok(Value::nil()),
  }
}

pub fn group_id_fn(ctx: &mut ZuriContext) -> Result<Value, String> {
  enforce_arg_count!(ctx, 1);
  enforce_arg_type!(ctx, 0, ArgType::String);

  match account_id(ctx.args[0].as_str(), true) {
    Some(id) => Ok(Value::number(id as f64)),
    None => Ok(Value::nil()),
  }
}

#[cfg(unix)]
fn account_name(id: u32, group: bool) -> Option<String> {
  use std::ffi::CStr;

  let mut buffer = vec![0 as libc::c_char; 16384];
  unsafe {
    if group {
      let mut entry: libc::group = std::mem::zeroed();
      let mut result: *mut libc::group = std::ptr::null_mut();
      let rc = libc::getgrgid_r(
        id as libc::gid_t,
        &mut entry,
        buffer.as_mut_ptr(),
        buffer.len(),
        &mut result,
      );
      if rc != 0 || result.is_null() || entry.gr_name.is_null() {
        return None;
      }
      Some(CStr::from_ptr(entry.gr_name).to_string_lossy().into_owned())
    } else {
      let mut entry: libc::passwd = std::mem::zeroed();
      let mut result: *mut libc::passwd = std::ptr::null_mut();
      let rc = libc::getpwuid_r(
        id as libc::uid_t,
        &mut entry,
        buffer.as_mut_ptr(),
        buffer.len(),
        &mut result,
      );
      if rc != 0 || result.is_null() || entry.pw_name.is_null() {
        return None;
      }
      Some(CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned())
    }
  }
}

#[cfg(unix)]
fn account_id(name: &str, group: bool) -> Option<u32> {
  use std::ffi::CString;

  let c_name = CString::new(name).ok()?;
  let mut buffer = vec![0 as libc::c_char; 16384];
  unsafe {
    if group {
      let mut entry: libc::group = std::mem::zeroed();
      let mut result: *mut libc::group = std::ptr::null_mut();
      let rc = libc::getgrnam_r(
        c_name.as_ptr(),
        &mut entry,
        buffer.as_mut_ptr(),
        buffer.len(),
        &mut result,
      );
      if rc != 0 || result.is_null() {
        return None;
      }
      Some(entry.gr_gid as u32)
    } else {
      let mut entry: libc::passwd = std::mem::zeroed();
      let mut result: *mut libc::passwd = std::ptr::null_mut();
      let rc = libc::getpwnam_r(
        c_name.as_ptr(),
        &mut entry,
        buffer.as_mut_ptr(),
        buffer.len(),
        &mut result,
      );
      if rc != 0 || result.is_null() {
        return None;
      }
      Some(entry.pw_uid as u32)
    }
  }
}

#[cfg(not(unix))]
fn account_name(_id: u32, _group: bool) -> Option<String> {
  None
}

#[cfg(not(unix))]
fn account_id(_name: &str, _group: bool) -> Option<u32> {
  None
}
