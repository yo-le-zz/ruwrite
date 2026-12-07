//! Démontre qu'un programme peut se modifier lui-même en cours
//! d'exécution : il ouvre son propre exécutable (`Executable::open_self`),
//! réécrit l'un de ses propres `static`, puis applique le patch à sa
//! propre mémoire (`commit_self`) — sans processus externe, sans `pid` à
//! lui passer de l'extérieur.

use ruwrite::Executable;

static mut MODE: i32 = 1;

#[allow(static_mut_refs)]
fn behavior() -> &'static str {
    unsafe {
        if MODE == 1 {
            "cautious"
        } else {
            "aggressive"
        }
    }
}

fn main() {
    println!("before={}", behavior());

    let mut exe = Executable::open_self().expect("open_self");
    exe.set_static("MODE", 2i32).expect("set_static");
    exe.commit_self().expect("commit_self");

    println!("after={}", behavior());
}
