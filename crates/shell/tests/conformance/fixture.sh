mkdir -p w/src/sub w/docs w/empty home
printf 'fn main() {\n    println!("hello");\n}\n' > w/src/main.rs
printf 'pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n// TODO: more\n' > w/src/lib.rs
printf 'mod x;\n' > w/src/sub/mod.rs
printf 'line1\nline2\nline3\nline4\nline5\n' > w/five.txt
printf 'banana\napple\ncherry\napple\nBanana\n10\n9\n100\n' > w/fruits.txt
printf 'name,age,city\nalice,30,paris\nbob,25,berlin\ncarol,35,rome\n' > w/people.csv
printf '# Title\n\nSome text with foo and Foo.\nAnother foo line.\nNo match here.\n' > w/docs/readme.md
printf 'key=value\nfoo=bar\n# comment\nempty=\n' > w/config.ini
printf 'no newline at end' > w/nonl.txt
printf '' > w/empty.txt
printf 'hello world\n' > w/.hidden
printf 'a b  c\td\n' > w/spaces.txt
