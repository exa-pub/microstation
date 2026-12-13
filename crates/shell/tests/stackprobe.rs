mod common;
use common::*;

fn try_cmd(stack_kb: usize, cmd: String) -> bool {
    let h = std::thread::Builder::new()
        .stack_size(stack_kb * 1024)
        .spawn(move || {
            let st = station();
            let _ = run(&st.s, &cmd);
        })
        .unwrap();
    h.join().is_ok()
}

#[test]
#[ignore]
fn probe() {
    let idx: usize = std::env::var("PROBE").unwrap().parse().unwrap();
    let kb: usize = std::env::var("KB").unwrap().parse().unwrap();
    let cmds: Vec<String> = vec![
        "echo hi".into(),
        "echo hi | cat | cat | cat | wc -l".into(),
        "for i in 1 2; do for j in 1 2; do if true; then case $i in 1) echo $(echo $(echo $i$j));; *) :;; esac; fi; done; done".into(),
        "f() { if [ $1 -gt 0 ]; then f $(($1-1)); else echo bottom; fi; }; f 10".into(),
        "find / -type f | xargs -n 3 wc -c | tail -1".into(),
        "(".repeat(200) + "echo x" + &")".repeat(200),
        "f() { f; }; f".into(),
        "echo 'eval \"$(cat /tmp/self.sh)\"' > /tmp/self.sh; sh /tmp/self.sh".into(),
        format!("echo {}echo x{}", "$(".repeat(60), ")".repeat(60)),
        format!("echo $(({}1{}))", "(".repeat(300), ")".repeat(300)),
        format!("echo x | grep -E '{}a{}'", "(".repeat(300), ")".repeat(300)),
        format!("[ {} x = x {} ]", "\\( ".repeat(100), " \\)".repeat(100)),
        format!("find / {} -name x {}", "\\( ".repeat(100), " \\)".repeat(100)),
        "grep -rn station / | wc -l".into(),
        "sed -n '1,3p' /README.md | sort | uniq -c".into(),
        "f() { if [ $1 -gt 0 ]; then f $(($1-1)); else echo bottom; fi; }; f 0".into(),
        "f() { if [ $1 -gt 0 ]; then f $(($1-1)); else echo bottom; fi; }; f 8".into(),
        "f() { if [ $1 -gt 0 ]; then f $(($1-1)); else echo bottom; fi; }; f 16".into(),
        "f() { [ $1 -gt 0 ] && f $(($1-1)); }; f 16".into(),
        "if true; then if true; then if true; then if true; then if true; then if true; then if true; then if true; then echo deep; fi; fi; fi; fi; fi; fi; fi; fi".into(),
        "echo $(echo $(echo $(echo $(echo $(echo $(echo $(echo x)))))))".into(),
        "true".into(),
        "sed -n '1,3p' /README.md | sort | uniq -c".into(),
    ];
    let ok = try_cmd(kb, cmds[idx].clone());
    println!("PROBE {idx} {kb} {ok}");
}
