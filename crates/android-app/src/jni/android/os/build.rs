use jni::{Env, jni_sig, jni_str};

/// `android.os.Build.VERSION.SDK_INT`.
pub fn sdk_int(env: &mut Env<'_>) -> anyhow::Result<i32> {
    let version = jni_str!("android/os/Build$VERSION");
    Ok(env
        .get_static_field(version, jni_str!("SDK_INT"), jni_sig!("I"))?
        .i()?)
}
