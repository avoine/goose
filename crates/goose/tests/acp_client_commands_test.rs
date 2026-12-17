use agent_client_protocol::schema::v1::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, ContentBlock,
    InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, SessionId, SessionNotification, SessionUpdate, StopReason, TextContent,
    UnstructuredCommandInput,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{on_receive_request, Agent as SacpAgent, ByteStreams};
use futures::StreamExt;
use goose::acp::{AcpProvider, AcpProviderConfig};
use goose::config::GooseMode;
use goose::providers::base::Provider;
use oi_kit_providers::model::ModelConfig;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::time::{timeout, Duration};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[tokio::test]
async fn client_identifies_itself_and_exposes_advertised_commands() {
    let (client_read, agent_write) = tokio::io::duplex(64 * 1024);
    let (agent_read, client_write) = tokio::io::duplex(64 * 1024);

    let client_info = Arc::new(Mutex::new(None));
    let recorded_client_info = client_info.clone();
    let prompts: Arc<Mutex<Vec<Vec<ContentBlock>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_prompts = prompts.clone();

    let agent = tokio::spawn(async move {
        SacpAgent
            .builder()
            .name("scripted-agent")
            .on_receive_request(
                async move |req: InitializeRequest, responder, _cx| {
                    *recorded_client_info.lock().unwrap() = req.client_info.map(|info| info.name);
                    responder.respond(InitializeResponse::new(ProtocolVersion::LATEST))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async |_req: NewSessionRequest, responder, cx| {
                    let session_id = SessionId::new("telephone-session");
                    responder.respond(NewSessionResponse::new(session_id.clone()))?;
                    cx.send_notification(SessionNotification::new(
                        session_id,
                        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
                            AvailableCommand::new(
                                "telephone",
                                "Copier cette session dans un salon Matrix",
                            )
                            .input(
                                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                                    "un titre, puis qui inviter",
                                )),
                            ),
                        ])),
                    ))?;
                    Ok(())
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: PromptRequest, responder, _cx| {
                    recorded_prompts.lock().unwrap().push(req.prompt);
                    responder.respond(PromptResponse::new(StopReason::EndTurn))
                },
                on_receive_request!(),
            )
            .connect_to(ByteStreams::new(
                agent_write.compat_write(),
                agent_read.compat(),
            ))
            .await
    });

    let config = AcpProviderConfig {
        command: "unused".into(),
        args: vec![],
        env: vec![],
        env_remove: vec![],
        work_dir: std::env::temp_dir(),
        mcp_servers: vec![],
        session_mode_id: None,
        session_config_options: vec![],
        model_config_option_id: None,
        mode_mapping: HashMap::new(),
        notification_callback: None,
    };
    let provider = AcpProvider::connect_with_transport(
        "scripted-acp".to_string(),
        GooseMode::default(),
        config,
        ByteStreams::new(client_write.compat_write(), client_read.compat()),
    )
    .await
    .expect("provider should connect to the scripted agent");

    assert_eq!(client_info.lock().unwrap().as_deref(), Some("goose"));

    timeout(Duration::from_secs(2), async {
        while goose::acp::available_commands("telephone-session").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("agent commands should be available");

    let commands = goose::acp::available_commands("telephone-session");
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "telephone");
    assert_eq!(
        commands[0].description,
        "Copier cette session dans un salon Matrix"
    );
    assert_eq!(
        commands[0].input_hint.as_deref(),
        Some("un titre, puis qui inviter")
    );

    let messages = vec![
        goose::conversation::message::Message::assistant().with_text("prior answer"),
        goose::conversation::message::Message::user()
            .with_text("/telephone Faire les courses @patrick:maison"),
    ];
    let mut stream = provider
        .stream(&ModelConfig::new("current"), "", &messages, &[])
        .await
        .unwrap();
    while stream.next().await.is_some() {}

    let prompts = prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].len(), 1);
    match &prompts[0][0] {
        ContentBlock::Text(TextContent { text, .. }) => {
            assert_eq!(text, "/telephone Faire les courses @patrick:maison");
        }
        other => panic!("expected text block, got {other:?}"),
    }

    drop(provider);
    agent.abort();
}
