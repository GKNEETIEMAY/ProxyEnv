use std::{collections::HashMap, path::PathBuf};

use sysinfo::System;

#[derive(Debug, Clone)]
pub struct RunningProcess {
    pub pid: u32,
    pub name: String,
    pub start_time: u64,
    pub parent_pid: Option<u32>,
    pub exe_path: Option<PathBuf>,
}

pub fn enumerate() -> HashMap<u32, RunningProcess> {
    let system = System::new_all();
    system
        .processes()
        .iter()
        .map(|(pid, process)| {
            let pid = pid.as_u32();
            (
                pid,
                RunningProcess {
                    pid,
                    name: process.name().to_string_lossy().to_ascii_lowercase(),
                    start_time: process.start_time(),
                    parent_pid: process.parent().map(|parent| parent.as_u32()),
                    exe_path: process.exe().map(|path| path.to_path_buf()),
                },
            )
        })
        .collect()
}
