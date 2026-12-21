// SPDX-License-Identifier: MIT

use rt_bench::skydive_suite::default_12_tasks;

fn main() {
    let tasks = default_12_tasks();
    for t in &tasks {
        println!(
            "{}\t{}\tconfirm={}\t{}",
            t.id, t.category, t.requires_confirmation, t.expected_check
        );
    }
    println!("total={} tasks", tasks.len());
}
