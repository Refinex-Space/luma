use super::*;
use client::{ChannelId, Client, CollaborationSettings, UserStore, test::FakeServer};
use clock::FakeSystemClock;
use gpui::{App, AppContext as _, Entity};
use http_client::FakeHttpClient;
use rpc::proto::{self};
use settings::{Settings, SettingsStore};

#[gpui::test]
async fn test_disabling_collaboration_cancels_pending_notes(cx: &mut gpui::TestAppContext) {
    let store = cx.update(init_test);
    cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: true }, cx);
    });
    let pending = store.update(cx, |store, cx| store.open_channel_buffer(ChannelId(1), cx));
    cx.update(|cx| {
        update_channels(
            &store,
            proto::UpdateChannels {
                channels: vec![proto::Channel {
                    id: 1,
                    name: "team".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            cx,
        );
    });
    cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: false }, cx);
    });
    cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: true }, cx);
        assert_eq!(store.read(cx).channel_count(), 0);
    });
    assert!(pending.await.is_err());
}

#[gpui::test]
async fn test_disabling_collaboration_keeps_offline_edits_local(cx: &mut gpui::TestAppContext) {
    let store = cx.update(init_test);
    let client = store.read_with(cx, |store, _| store.client());
    let server = FakeServer::for_client(42, &client, cx).await;
    cx.run_until_parked();
    let pending = cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: true }, cx);
        update_channels(
            &store,
            proto::UpdateChannels {
                channels: vec![proto::Channel {
                    id: 1,
                    name: "team".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            cx,
        );
        store.update(cx, |store, cx| store.open_channel_buffer(ChannelId(1), cx))
    });
    let second_open = store.update(cx, |store, cx| store.open_channel_buffer(ChannelId(1), cx));
    let request = server
        .receive::<proto::JoinChannelBuffer>()
        .await
        .expect("join notes");
    server.respond(
        request.receipt(),
        proto::JoinChannelBufferResponse {
            buffer_id: 1,
            replica_id: 1,
            ..Default::default()
        },
    );
    let notes = pending.await.expect("open notes");
    assert_eq!(
        second_open.await.expect("open the same notes").entity_id(),
        notes.entity_id()
    );
    let buffer = notes.update(cx, |notes, _| {
        notes.set_rejoining(true);
        notes.buffer()
    });
    buffer.update(cx, |buffer, cx| {
        buffer.set_capability(language::Capability::ReadWrite, cx);
        buffer.edit([(0..0, "local draft")], None, cx);
    });
    cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: false }, cx);
    });
    cx.update(|cx| {
        CollaborationSettings::override_global(CollaborationSettings { enabled: true }, cx);
        assert!(!notes.read(cx).is_connected());
        assert!(!store.read(cx).has_open_channel_buffer(ChannelId(1), cx));
        assert_eq!(buffer.read(cx).text(), "local draft");
    });
}

#[gpui::test]
fn test_update_channels(cx: &mut App) {
    let channel_store = init_test(cx);

    update_channels(
        &channel_store,
        proto::UpdateChannels {
            channels: vec![
                proto::Channel {
                    id: 1,
                    name: "b".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: Vec::new(),
                    channel_order: 1,
                },
                proto::Channel {
                    id: 2,
                    name: "a".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: Vec::new(),
                    channel_order: 2,
                },
            ],
            ..Default::default()
        },
        cx,
    );
    assert_channels(
        &channel_store,
        &[
            //
            (0, "b".to_string()),
            (0, "a".to_string()),
        ],
        cx,
    );

    update_channels(
        &channel_store,
        proto::UpdateChannels {
            channels: vec![
                proto::Channel {
                    id: 3,
                    name: "x".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: vec![1],
                    channel_order: 1,
                },
                proto::Channel {
                    id: 4,
                    name: "y".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: vec![2],
                    channel_order: 1,
                },
            ],
            ..Default::default()
        },
        cx,
    );
    assert_channels(
        &channel_store,
        &[
            (0, "b".to_string()),
            (1, "x".to_string()),
            (0, "a".to_string()),
            (1, "y".to_string()),
        ],
        cx,
    );
}

#[gpui::test]
fn test_update_channels_order_independent(cx: &mut App) {
    /// Based on: https://stackoverflow.com/a/59939809
    fn unique_permutations<T: Clone>(items: Vec<T>) -> Vec<Vec<T>> {
        if items.len() == 1 {
            vec![items]
        } else {
            let mut output: Vec<Vec<T>> = vec![];

            for (ix, first) in items.iter().enumerate() {
                let mut remaining_elements = items.clone();
                remaining_elements.remove(ix);
                for mut permutation in unique_permutations(remaining_elements) {
                    permutation.insert(0, first.clone());
                    output.push(permutation);
                }
            }
            output
        }
    }

    let test_data = vec![
        proto::Channel {
            id: 6,
            name: "β".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: vec![1, 3],
            channel_order: 1,
        },
        proto::Channel {
            id: 5,
            name: "α".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: vec![1],
            channel_order: 2,
        },
        proto::Channel {
            id: 3,
            name: "x".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: vec![1],
            channel_order: 1,
        },
        proto::Channel {
            id: 4,
            name: "y".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: vec![2],
            channel_order: 1,
        },
        proto::Channel {
            id: 1,
            name: "b".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: Vec::new(),
            channel_order: 1,
        },
        proto::Channel {
            id: 2,
            name: "a".to_string(),
            visibility: proto::ChannelVisibility::Members as i32,
            parent_path: Vec::new(),
            channel_order: 2,
        },
    ];

    let channel_store = init_test(cx);
    let permutations = unique_permutations(test_data);

    for test_instance in permutations {
        channel_store.update(cx, |channel_store, _| channel_store.reset());

        update_channels(
            &channel_store,
            proto::UpdateChannels {
                channels: test_instance,
                ..Default::default()
            },
            cx,
        );

        assert_channels(
            &channel_store,
            &[
                (0, "b".to_string()),
                (1, "x".to_string()),
                (2, "β".to_string()),
                (1, "α".to_string()),
                (0, "a".to_string()),
                (1, "y".to_string()),
            ],
            cx,
        );
    }
}

#[gpui::test]
fn test_dangling_channel_paths(cx: &mut App) {
    let channel_store = init_test(cx);

    update_channels(
        &channel_store,
        proto::UpdateChannels {
            channels: vec![
                proto::Channel {
                    id: 0,
                    name: "a".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: vec![],
                    channel_order: 1,
                },
                proto::Channel {
                    id: 1,
                    name: "b".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: vec![0],
                    channel_order: 1,
                },
                proto::Channel {
                    id: 2,
                    name: "c".to_string(),
                    visibility: proto::ChannelVisibility::Members as i32,
                    parent_path: vec![0, 1],
                    channel_order: 1,
                },
            ],
            ..Default::default()
        },
        cx,
    );
    // Sanity check
    assert_channels(
        &channel_store,
        &[
            //
            (0, "a".to_string()),
            (1, "b".to_string()),
            (2, "c".to_string()),
        ],
        cx,
    );

    update_channels(
        &channel_store,
        proto::UpdateChannels {
            delete_channels: vec![1, 2],
            ..Default::default()
        },
        cx,
    );

    // Make sure that the 1/2/3 path is gone
    assert_channels(&channel_store, &[(0, "a".to_string())], cx);
}

fn init_test(cx: &mut App) -> Entity<ChannelStore> {
    let settings_store = SettingsStore::test(cx);
    cx.set_global(settings_store);
    release_channel::init(semver::Version::new(0, 0, 0), cx);

    let clock = Arc::new(FakeSystemClock::new());
    let http = FakeHttpClient::with_404_response();
    let client = Client::new(clock, http, cx);
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));

    client::init(&client, cx);
    crate::init(&client, user_store, cx);

    ChannelStore::global(cx)
}

fn update_channels(
    channel_store: &Entity<ChannelStore>,
    message: proto::UpdateChannels,
    cx: &mut App,
) {
    let task = channel_store.update(cx, |store, cx| store.update_channels(message, cx));
    assert!(task.is_none());
}

#[track_caller]
fn assert_channels(
    channel_store: &Entity<ChannelStore>,
    expected_channels: &[(usize, String)],
    cx: &mut App,
) {
    let actual = channel_store.update(cx, |store, _| {
        store
            .ordered_channels()
            .map(|(depth, channel)| (depth, channel.name.to_string()))
            .collect::<Vec<_>>()
    });
    assert_eq!(actual, expected_channels);
}
