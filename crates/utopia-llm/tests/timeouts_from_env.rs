//! 超时跟部署走（#1510）：`UTOPIA_LLM_CONNECT_TIMEOUT_SECS`、`UTOPIA_LLM_READ_TIMEOUT_SECS`
//! 设了，`LlmClient::new` 就按它们建连、判沉默。
//!
//! **这个文件只能有这一条测试。** 环境变量只在进程里读一次，测试又是并行跑的：第二条测试
//! 设别的值，谁先建客户端谁说了算。要测别的超时值，另开一个测试二进制

use std::time::{Duration, Instant};

use utopia_llm::{ChatMessage, LlmClient};

#[tokio::test]
async fn the_timeouts_follow_the_deployment_setting() {
    std::env::set_var("UTOPIA_LLM_CONNECT_TIMEOUT_SECS", "2");
    std::env::set_var("UTOPIA_LLM_READ_TIMEOUT_SECS", "1");
    assert_eq!(
        utopia_llm::configured_timeouts(),
        (Duration::from_secs(2), Duration::from_secs(1))
    );

    // 接了连接却一个字节都不回的端点：本地模型冷加载时就是这样
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;
        drop(socket);
    });

    let started = Instant::now();
    let reply = tokio::time::timeout(
        Duration::from_secs(20),
        LlmClient::new(&format!("http://{addr}"), None, "m").chat(&[ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }]),
    )
    .await
    .expect("still waiting after 20 s, though the read timeout was set to 1 s");
    server.abort();

    assert!(reply.is_err(), "a silent endpoint cannot answer");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "gave up after {:?}",
        started.elapsed()
    );
}
