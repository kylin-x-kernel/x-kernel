// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Shared test fixtures: a small CIL policy exercising classes, attributes,
//! transitions, roles, users, booleans and initial SIDs.

use crate::{cil, policy::Policy};

/// A miniature CIL policy. Class order fixes indices: security=1, process=2,
/// file=3, dir=4, anon_inode=5, unix_stream_socket=6.
pub(crate) const MINI: &str = r#"
; a comment (with parens
(classorder (security process file dir anon_inode unix_stream_socket))
(class security (compute_av compute_create))
(class process (fork transition))
(class file (ioctl read write execute execute_no_trans entrypoint))
(class dir (read write add_name search))
(class anon_inode (ioctl read write))
(class unix_stream_socket (ioctl read write create connect))
(type init) (type kernel) (type shell) (type logd) (type logd_exec)
(type init_exec) (type system_file) (type tmpfs) (type appdomain_tmpfs)
(type shell_userfaultfd) (type test_t) (type test_exec)
(type hal_audio_default) (type hal_audio_default_exec) (type app_exec_data_file)
(typealiasactual rs_data_file app_exec_data_file)
(typeattributeset domain (init kernel shell logd))
(typeattributeset init_only (init))
(typeattributeset not_init (and (domain) (not (init kernel))))
(typetransition init logd_exec process logd)
(typetransition kernel init_exec process init)
(typetransition init_only hal_audio_default_exec process hal_audio_default)
(typetransition not_init test_exec process test_t)
(typetransition shell tmpfs file appdomain_tmpfs)
(typetransition shell shell anon_inode "[userfaultfd]" shell_userfaultfd)
(allow domain test_exec (file (read execute)))
(role r) (roletype r domain) (role object_r)
(user u) (userrole u r)
(boolean test_bool true)
(sid kernel) (sidcontext kernel (u r kernel ((s0))))
(sidorder (kernel))
(policycap open_perms)
"#;

/// Parses [`MINI`].
pub(crate) fn mini() -> Policy {
    cil::parse_cil(&[MINI])
}
