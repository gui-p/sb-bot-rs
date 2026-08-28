use dirs;
use eframe::NativeOptions;
use eframe::{
    App, Frame,
    egui::{Ui, ViewportBuilder},
};
use egui::CentralPanel;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use serenity::all::{Cache, Channel, ChannelId, ChannelType, GuildId, Http};
use serenity::async_trait;
use serenity::builder::CreateMessage;
use serenity::model::channel::Message;
use serenity::prelude::*;
use serenity::utils::MessageBuilder;
use songbird::events::{Event, EventHandler as VoiceEventHandler};
use songbird::input::YoutubeDl;
use songbird::tracks::{PlayMode, TrackHandle};
use songbird::{EventContext, SerenityInit, Songbird, TrackEvent};
use std::convert::AsRef;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::fs;
use uuid::Uuid;

struct TrackErrorNotifier;

#[async_trait]
impl VoiceEventHandler for TrackErrorNotifier {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(track_list) = ctx {
            for (state, handle) in *track_list {
                println!(
                    "Track {:?} encountered an error: {:?}",
                    handle.uuid(),
                    state.playing
                );
            }
        }

        None
    }
}

#[derive(Default)]
struct Bot {
    pub songbird: OnceLock<Arc<Songbird>>,
    pub http: OnceLock<Arc<Http>>,
    pub cache: OnceLock<Arc<Cache>>,
    pub guilds: RwLock<Vec<Arc<GuildInfo>>>,
}

#[derive(Clone)]
struct GuildInfo {
    pub id: GuildId,
    pub name: String,
    pub channels: Vec<Arc<ChannelInfo>>,
}

impl GuildInfo {
    fn new(id: GuildId, name: String, channels: Vec<Arc<ChannelInfo>>) -> GuildInfo {
        GuildInfo { id, name, channels }
    }
}

impl PartialEq for GuildInfo {
    fn eq(&self, another: &Self) -> bool {
        self.id == another.id
    }
}

#[derive(Clone)]
struct ChannelInfo {
    pub id: ChannelId,
    pub name: String,
}

impl ChannelInfo {
    fn new(id: ChannelId, name: String) -> ChannelInfo {
        ChannelInfo { id, name }
    }
}

impl PartialEq for ChannelInfo {
    fn eq(&self, another: &Self) -> bool {
        self.id == another.id
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct YtAudio {
    pub name: String,
    pub url: String,
    pub id: Uuid,
}

impl PartialEq for YtAudio {
    fn eq(&self, another: &Self) -> bool {
        self.id == another.id || self.url == another.url
    }
}

struct Soundboard {
    pub audios: RwLock<Vec<YtAudio>>,
    pub current: Mutex<Option<Uuid>>,
    pub handle: RwLock<Option<TrackHandle>>,
}

impl Default for Soundboard {
    fn default() -> Self {
        Soundboard {
            audios: RwLock::new(vec![]),
            current: Mutex::new(Option::None),
            handle: RwLock::new(Option::None),
        }
    }
}

#[derive(Clone)]
struct AppState {
    pub bot: Arc<Bot>,
    pub text_url: String,
    pub play_guild: Option<Arc<GuildInfo>>,
    pub play_channel: Option<Arc<ChannelInfo>>,
    pub soundboard: Arc<Soundboard>,
    pub http_client: HttpClient,
    pub default_guild_name: &'static str,
    pub track_save_file: PathBuf,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            bot: Arc::new(Bot::default()),
            text_url: String::from("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            play_guild: Option::None,
            play_channel: Option::None,
            soundboard: Arc::new(Soundboard::default()),
            http_client: HttpClient::new(),
            default_guild_name: "No name guild",
            track_save_file: PathBuf::new(),
        }
    }
}

impl AppState {
    fn get_play_guild_name(&self) -> String {
        match &self.play_guild {
            Some(guild) => guild.name.clone(),
            None => String::from("No guild found"),
        }
    }

    fn get_play_channel_name(&self) -> String {
        match &self.play_channel {
            Some(channel) => channel.name.clone(),
            None => String::from("No channel found"),
        }
    }

    fn join_channel(&self) -> Result<(), &'static str> {
        println!("Trying to join voice channel.");

        let bot = self.bot.clone();
        let Some(guild) = &self.play_guild else {
            return Err("No guild selected");
        };

        let Some(channel) = &self.play_channel else {
            return Err("No channel selected");
        };

        let guild_id = guild.id.clone();
        let channel_id = channel.id.clone();

        tokio::spawn(async move {
            match voice_join(bot.songbird.clone(), guild_id, channel_id).await {
                Ok(ok) => {
                    println!("{}", ok);
                }
                Err(err) => println!("{}", err),
            };
        });

        return Ok(());
    }

    fn play_song(&self) -> Result<(), &'static str> {
        if !self.text_url.is_empty() {
            let bot = self.bot.clone();
            let http_client = self.http_client.clone();
            let url = self.text_url.clone();

            let Some(guild) = &self.play_guild else {
                return Err("No guild selected");
            };

            let guild_id = guild.id.clone();

            tokio::spawn(async move {
                match voice_play(bot.songbird.clone(), http_client, url, guild_id).await {
                    Ok(_) => println!("Playing"),
                    Err(err) => println!("{}", err),
                };
            });

            return Ok(());
        }

        Err("No url")
    }

    fn play(&self, audio: &YtAudio) -> Result<(), String> {
        let app = self.clone();
        let bot = self.bot.clone();
        let http_client = self.http_client.clone();

        let Some(guild) = &self.play_guild else {
            return Err("No guild selected".to_string());
        };

        let guild_id = guild.id.clone();
        let new_current_uuid = audio.id.clone();
        let new_current_url = audio.url.clone();
        let soundboard = self.soundboard.clone();

        let Ok(mut current_track_lock) = soundboard.current.lock() else {
            return Err("Couldn't acquire lock on current track!".to_string());
        };

        if let Some(current_track_uuid) = *current_track_lock {
            let current_track_name: String = match self.soundboard.audios.try_read() {
                Ok(all_audios_lock) => {
                    match all_audios_lock
                        .iter()
                        .find(|audio| audio.id == current_track_uuid)
                    {
                        Some(audio) => audio.name.clone(),
                        None => "Audio name was not found!".to_string(),
                    }
                }
                Err(_) => "Could not acquire lock on audios list".to_string(),
            };

            let error_msg = format!("{} {}", "There is a track playing!", current_track_name);
            drop(current_track_lock);
            return Err(error_msg);
        };

        *current_track_lock = Some(new_current_uuid);
        drop(current_track_lock);

        tokio::spawn(async move {
            let handle = match voice_play(
                bot.songbird.clone(),
                http_client,
                new_current_url,
                guild_id,
            )
            .await
            {
                Ok(handle) => handle,
                Err(err) => {
                    println!("{}", err);
                    return;
                }
            };

            let Ok(mut handle_lock) = soundboard.handle.try_write() else {
                println!("Could not take the current audio handle!");
                return;
            };

            _ = handle.add_event(Event::Track(TrackEvent::End), app);

            *handle_lock = Some(handle);
        });

        return Ok(());
    }

    fn stop(&self) -> Result<(), String> {
        let Ok(mut handle_track_lock) = self.soundboard.handle.try_write() else {
            return Err("Could not acquire lock on current track handle".to_string());
        };

        let Ok(mut current_track_lock) = self.soundboard.current.lock() else {
            return Err("Could not acquire lock on current track uuid".to_string());
        };

        match &*handle_track_lock {
            Some(handle_track) => {
                if let Err(control_error) = handle_track.stop() {
                    return Err(format!("{:?}", control_error));
                }
                *handle_track_lock = Option::None;
                *current_track_lock = Option::None;
            }
            None => return Err("There is no current track".to_string()),
        };

        Ok(())
    }

    fn add_sound(&self) {
        let http_client = self.http_client.clone();
        let url = self.text_url.clone();
        let soundboard = self.soundboard.clone();
        let savefile = self.track_save_file.clone();

        tokio::spawn(async move {
            let Ok(yt_audio) = get_sound(http_client, url).await else {
                println!("Error during sound search");
                return;
            };

            let mut audios_write_lock = soundboard.audios.write().await;
            audios_write_lock.push(yt_audio);

            let Err(why) = save_tracks(&savefile, &audios_write_lock).await else {
                return;
            };

            println!("Error saving tracks {why}");
        });
    }
}

impl App for AppState {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        CentralPanel::default().show(ui, |ui| {
            ui.heading("SoundBot");
            ui.add(egui::TextEdit::singleline(&mut self.text_url));

            if ui.button("+").clicked() {
                self.add_sound();
            }

            egui::ComboBox::from_label("Choose a guild")
                .selected_text(format!("{:?}", self.get_play_guild_name()))
                .show_ui(ui, |ui| {
                    let guilds = &self.bot.guilds;
                    if let Ok(guilds_read_lock) = guilds.try_read() {
                        for guild in guilds_read_lock.iter() {
                            ui.selectable_value(
                                &mut self.play_guild,
                                Some(guild.clone()),
                                guild.name.clone(),
                            );
                        }
                    } else {
                        ui.label("Loading guilds...");
                    }
                });

            egui::ComboBox::from_label("Choose a channel")
                .selected_text(format!("{:?}", self.get_play_channel_name()))
                .show_ui(ui, |ui| {
                    let Some(guild) = &self.play_guild else {
                        ui.label("No guild selected");
                        return;
                    };

                    for channel in &guild.channels {
                        ui.selectable_value(
                            &mut self.play_channel,
                            Some(channel.clone()),
                            channel.name.clone(),
                        );
                    }
                });

            if ui.add(egui::Button::new("Join channel")).clicked() {
                if let Err(why) = self.join_channel() {
                    println!("{}", why);
                }
            }

            if ui.add(egui::Button::new("Play from source")).clicked() {
                if let Err(why) = self.play_song() {
                    println!("{}", why);
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            ui.heading("Soundboard");
            ui.add_space(4.0);

            match self.soundboard.audios.try_read() {
                Ok(read_lock) => {
                    if read_lock.is_empty() {
                        ui.label("No sounds added yet.");
                    } else {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                            ui.horizontal_wrapped(|ui| {
                                for audio in read_lock.iter() {
                                    egui::Frame::new()
                                        .fill(ui.visuals().faint_bg_color)
                                        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                                        .corner_radius(egui::CornerRadius::same(8))
                                        .inner_margin(egui::Margin::symmetric(10, 8))
                                        .show(ui, |ui| {
                                            ui.set_width(140.0);
                                            ui.vertical(|ui| {
                                                ui.label(egui::RichText::new(&audio.name).strong());
                                                ui.add_space(6.0);
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let Ok(current_id_lock) =
                                                            self.soundboard.current.lock()
                                                        else {
                                                            if ui.add(egui::Button::new("▶ Play")).clicked() {
                                                                println!("Current track id lock could not be acquired");
                                                            }
                                                            return;
                                                        };

                                                        if Some(audio.id) == *current_id_lock {

                                                            drop(current_id_lock);
                                                            if ui
                                                                .add(egui::Button::new("⏹ Stop"))
                                                                .clicked()
                                                            {
                                                                if let Err(why) = self.stop() {
                                                                    println!("{}", why);
                                                                }
                                                            }
                                                            return;
                                                        }

                                                        drop(current_id_lock);

                                                        if ui
                                                            .add(egui::Button::new("▶ Play"))
                                                            .clicked()
                                                        {
                                                            if let Err(why) = self.play(audio) {
                                                                println!("{}", why);
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                }
                            });
                        });
                    }
                }
                Err(why) => println!("Could not lock: {:?}", why),
            }
        });
    }
}

#[async_trait]
impl VoiceEventHandler for AppState {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(track_list) = ctx {
            for (state, _) in *track_list {
                if state.playing == PlayMode::Stop {
                    if let Ok(mut current_uuid_lock) = self.soundboard.current.lock() {
                        *current_uuid_lock = Option::None;
                        drop(current_uuid_lock);
                    }
                }
            }
        };

        Some(Event::Cancel)
    }
}

#[async_trait]
impl EventHandler for AppState {
    // On cache ready get ref to the instances of a bot
    async fn cache_ready(&self, ctx: Context, guilds: Vec<GuildId>) {
        match self.bot.http.set(ctx.http.clone()) {
            Ok(_) => println!("Http loaded"),
            Err(_) => println!("Http was already set"),
        };

        let _ = self.bot.cache.set(ctx.cache.clone());

        let data_lock = ctx.data.read().await;
        let _ = self.bot.songbird.set(
            data_lock
                .get::<songbird::SongbirdKey>()
                .cloned()
                .expect("Expected a songbird instance."),
        );

        let mut bot_guilds_lock = self.bot.guilds.write().await;
        for guild in guilds {
            let channels: Vec<Arc<ChannelInfo>> = match guild.channels(ctx.http.clone()).await {
                Ok(guild_table) => guild_table
                    .iter()
                    .filter(|(_, value)| value.kind == ChannelType::Voice)
                    .map(|(key, value)| Arc::new(ChannelInfo::new(key.clone(), value.name.clone())))
                    .collect(),
                Err(_) => vec![],
            };
            let new_guild = GuildInfo::new(
                guild,
                guild
                    .name(ctx.cache.clone())
                    .unwrap_or(String::from(self.default_guild_name)),
                channels,
            );
            bot_guilds_lock.push(Arc::new(new_guild));
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.content == "!me" {
            let mut dm_msg: String = String::from("Hello, ");
            dm_msg.push_str(&msg.author.name);

            let builder = CreateMessage::new().content(dm_msg);
            let dm = msg.author.dm(&ctx, builder).await;
            if let Err(why) = dm {
                println!("Error while directly messaging: {why}");
            }
        }

        if msg.content == "!ping" {
            let channel: Channel = match msg.channel_id.to_channel(&ctx).await {
                Ok(channel) => channel,
                Err(why) => {
                    println!("Error in locating caller msg channel: {why}");
                    return;
                }
            };

            let resp: String = MessageBuilder::new()
                .push("The user ")
                .mention(&msg.author)
                .push(" is pinging me from ")
                .mention(&channel)
                .build();

            match channel.id().say(&ctx, resp).await {
                Ok(_) => {}
                Err(why) => println!("Error pinging the message: {why}"),
            };
        }
    }
}

async fn voice_join(
    songbird: OnceLock<Arc<Songbird>>,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Result<&'static str, &'static str> {
    let Some(songbird) = songbird.get() else {
        return Err("No songbird ref available.");
    };

    if let Ok(handler_lock) = songbird.join(guild_id, channel_id).await {
        let mut handler = handler_lock.lock().await;
        handler.add_global_event(TrackEvent::Error.into(), TrackErrorNotifier);
    }

    Ok("Successfully joined discord")
}

async fn voice_play(
    songbird: OnceLock<Arc<Songbird>>,
    http_client: HttpClient,
    url: String,
    play_guild: GuildId,
) -> Result<TrackHandle, &'static str> {
    let Some(songbird) = songbird.get() else {
        return Err("No songbird ref available.");
    };
    let do_search = !url.starts_with("http");

    let guild_id = play_guild;

    let manager = songbird;

    if let Some(handler_lock) = manager.get(guild_id) {
        let mut handler = handler_lock.lock().await;

        let src = if do_search {
            YoutubeDl::new_search(http_client, url)
        } else {
            YoutubeDl::new(http_client, url)
        };

        let track_handle = handler.play_input(src.clone().into());
        return Ok(track_handle);
    }
    Err("Could not find call mutex with guild id!")
}

async fn get_sound(http_client: HttpClient, url: String) -> Result<YtAudio, &'static str> {
    let do_search = !url.starts_with("http");

    let mut src = if do_search {
        YoutubeDl::new_search(http_client, &url)
    } else {
        YoutubeDl::new(http_client, &url)
    };

    let Ok(results) = src.search(Some(1)).await else {
        return Err("No results where found");
    };

    let mut sound_name: String = String::from("No name");
    for result in results {
        sound_name = match result.title {
            Some(title) => title,
            None => String::from("No name"),
        }
    }

    let yt_audio = YtAudio {
        url: url,
        name: sound_name,
        id: Uuid::new_v4(),
    };

    Ok(yt_audio)
}

async fn read_create_saved_tracks(
    track_file_path: &PathBuf,
    content: impl AsRef<[u8]>,
) -> Vec<YtAudio> {
    let track_file_result = fs::read(&track_file_path).await;

    let file_bytes = match track_file_result {
        Ok(bytes) => bytes,
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => {
            if let Err(why) = fs::write(&track_file_path, &content).await {
                eprintln!("Error: {why}");
                std::process::exit(1);
            }
            content.as_ref().to_vec()
        }
        Err(why) => {
            eprintln!("Error: {why}");
            std::process::exit(1);
        }
    };

    match serde_json::from_slice::<Vec<YtAudio>>(&file_bytes) {
        Ok(tracks) => tracks,
        Err(why) => {
            eprintln!("Error: {why}");
            vec![]
        }
    }
}

async fn save_tracks(path: &PathBuf, tracks: &Vec<YtAudio>) -> Result<(), String> {
    let Ok(json) = serde_json::ser::to_string::<Vec<YtAudio>>(tracks) else {
        return Err("Error deserializing tracks".to_string());
    };

    if let Ok(_) = fs::write(path, json).await {
        return Err("Error writing the json file".to_string());
    }

    Ok(())
}

#[tokio::main]
async fn main() -> eframe::Result {
    let app_name = "SoundBot";

    let Some(local_data) = dirs::data_local_dir() else {
        eprintln!("No local data folder was found");
        std::process::exit(1)
    };

    let app_data_folder = local_data.join(app_name);
    println!("{:?}", app_data_folder);
    match fs::read_dir(&app_data_folder).await {
        Ok(_) => println!("Folder was found"),
        Err(why) => match why.kind() {
            std::io::ErrorKind::NotFound => {
                if let Err(why) = fs::create_dir(&app_data_folder).await {
                    eprintln!("Error: {why}");
                    std::process::exit(1)
                };
            }
            _ => {
                eprintln!("Error: {why}");
                std::process::exit(1)
            }
        },
    };

    let track_file_path = app_data_folder.join("tracks.json");
    let tracks: Vec<YtAudio> = read_create_saved_tracks(&track_file_path, "[]").await;

    let app_state = AppState {
        track_save_file: track_file_path,
        soundboard: Arc::new(Soundboard {
            audios: RwLock::new(tracks),
            ..Default::default()
        }),
        ..Default::default()
    };

    let token: String =
        env::var("DISCORD_TOKEN").expect("A token named DISCORD_TOKEN is expected.");
    println!("Hello, world! Token is {}", &token);

    let intents: GatewayIntents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::GUILDS
        | GatewayIntents::GUILD_VOICE_STATES;

    let mut client: Client = Client::builder(token, intents)
        .event_handler(app_state.clone())
        .register_songbird()
        .await
        .expect("Error during client creation");

    tokio::spawn(async move {
        if let Err(why) = client.start().await {
            println!("An error occourred: {why}");
        };
    });

    let eframe_options = NativeOptions {
        viewport: ViewportBuilder::default().with_inner_size([320.0, 240.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Sound Board Bot",
        eframe_options,
        Box::new(|_| Ok(Box::<AppState>::new(app_state))),
    )
}
