//! 仅为验证 secure_helper 模块可编译、单测可跑。

// dead_code 由模块自身的 #![allow(dead_code)] 关掉。
#[path = "../src/secure_helper.rs"]
mod secure_helper;

#[test]
fn module_compiles_and_describes_state() {
    assert!(!secure_helper::describe_state().is_empty());
    assert!(!secure_helper::capture_dir().as_os_str().is_empty());
}
