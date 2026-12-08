//! 调试用：确认「.NET 写的 BI_BITFIELDS 图片」现在能读出来（保留这个例子，排查剪贴板格式很有用）。
fn main() {
    let cb = hrafnspan_clipboard::create().expect("剪贴板后端不可用");
    match cb.get_text() {
        Ok(Some(t)) => println!("text=Some(len={})", t.len()),
        Ok(None) => println!("text=None"),
        Err(e) => println!("text=Err({e})"),
    }
    match cb.get_image() {
        Ok(Some(img)) => println!(
            "image={}x{} bytes={}",
            img.width,
            img.height,
            img.bgra.len()
        ),
        Ok(None) => println!("image=None"),
        Err(e) => println!("image=Err({e})"),
    }
}
