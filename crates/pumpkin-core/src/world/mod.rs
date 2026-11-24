use crate::block::entities::{
    BlockEntity, block_entity_from_nbt, block_entity_name, block_owns_block_entity,
    reload_block_entity, vanilla_block_entity_fields,
};
use dashmap::DashMap;
use pumpkin_data::chunk::Biome;
use pumpkin_data::damage::DamageType;
use pumpkin_data::item::{BedrockItem, BedrockItemVersion};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::poi_type::PoiType;
use pumpkin_protocol::bedrock::client::item_registry::{CItemRegistry, ItemData};
use pumpkin_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use pumpkin_protocol::bedrock::client::{
    CBiomeDefinitionList, CJigsawStructureData, CVoxelShapes, block_actor_data::CBlockActorData,
};
use pumpkin_protocol::bedrock::network_item::NetworkItemDescriptor;
use pumpkin_protocol::codec::data_component::data_to_proto_sound;
use pumpkin_world::generation::proto_chunk::{GenerationCache, ProtoChunk, StructureEntity};
use pumpkin_world::poi::{PoiStorage, SectionPos};
use rayon::prelude::*;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock, Weak};
use std::{collections::HashMap, sync::atomic::Ordering};
use tracing::{debug, error, info, trace, warn};

mod active_chunks;
mod block_entity_tickers;
pub mod block_getter;
pub mod brightness;
pub mod chunker;
mod entity_collision;
mod entity_index;
pub(crate) use entity_index::EntityIndex;
pub mod entity_islands;
pub mod explosion;
pub mod game_event;
pub mod generation_cache;
pub mod loot;
pub mod map;
mod neighbor_updater;
mod player_spawn_finder;
pub mod poi_scan;
pub mod portal;
pub mod raid;
pub mod random_sequences;
#[cfg(test)]
mod spawn_tests;
pub mod stopwatches;
pub mod structure_references;
pub mod time;

use crate::block::blocks::bubble_column;
use crate::block::{HandlePrecipitationArgs, RandomTickArgs};
use crate::world::chunker::is_within_chebyshev_distance;
use crate::{
    block::{BlockEvent, BlockEventQueue},
    entity::item::ItemEntity,
};
use crate::{
    block::{
        registry::BlockRegistry,
        {OnNeighborUpdateArgs, OnScheduledTickArgs},
    },
    command::client_suggestions,
    entity::{
        Entity, EntityBase, RemovalReason,
        player::Player,
        r#type::{load_entity_from_nbt, load_static_entity_from_nbt, self_and_passengers},
    },
    error::PumpkinError,
    net::{
        ClientPlatform,
        bedrock::BedrockClient,
        java::JavaClient,
        java::chunk_data::light::{changed_light_data, light_sections_with_data},
    },
    plugin::{
        block::block_break::BlockBreakEvent,
        player::{
            player_change_world::PlayerChangeWorldEvent, player_join::PlayerJoinEvent,
            player_leave::PlayerLeaveEvent, player_respawn::PlayerRespawnEvent,
        },
    },
    server::Server,
};
pub use active_chunks::ActiveChunks;
pub use active_chunks::TimedTicketType;
use active_chunks::{ActiveChunkTracker, ActivePlayerArea, SimulationTicket};
use arc_swap::{ArcSwap, ArcSwapOption};
use border::Worldborder;
pub use explosion::{
    BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    ExplosionInteraction, SimpleExplosionDamageCalculator,
};
use pumpkin_config::BasicConfiguration;
use pumpkin_data::block_properties::{
    SnowLikeProperties, WaterLikeProperties, blocks_movement, is_air,
};
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::MobCategory;
use pumpkin_data::fluid::FluidState;
use pumpkin_data::game_rules::{GameRule, GameRuleValue};
use pumpkin_data::noise_settings::NoiseSettings;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{
    Block, BlockStateId,
    entity::{EntityStatus, EntityType},
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::{Sound, SoundCategory},
    world::{RAW, WorldEvent},
};
use pumpkin_data::{BlockDirection, BlockState, HorizontalFacingExt, translation};
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::client::set_actor_data::{CSetActorData, PropertySyncData};
use pumpkin_protocol::bedrock::client::start_game::{CStartGame, ServerTelemetryData};
use pumpkin_protocol::java::client::play::{
    CBlockUpdate, CDisguisedChatMessage, CExplosion, CLightUpdate, CRespawn, CSetBlockDestroyStage,
    CWorldEvent, PlayerSpawnData,
};
use pumpkin_protocol::java::client::play::{CPlayerSpawnPosition, CSystemChatMessage};
use pumpkin_protocol::{
    BClientPacket, ClientPacket, IdOr, SoundEvent,
    bedrock::{
        client::{
            block_event::CBlockEvent as CBedrockBlockEvent,
            common::BuildPlatform,
            creative_content::{
                CCreativeContent, CreativeCategory, CreativeGroupInfoPayload,
                CreativeItemEntryPayload,
            },
            level_sound_event::CLevelSoundEvent,
            player_list::{CPlayerList, PlayerListEntry, Skin},
            remove_actor::CRemoveActor,
            start_game::{Experiments, GamePublishSetting, LevelSettings},
            update_attributes::{AttributeData, CUpdateAttributes},
        },
        server::{
            actor_event::{ActorEventID, SActorEvent},
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        self,
        client::play::{
            CBlockEntityData, CDamageEvent, CEntitySoundEffect, CEntityStatus, CGameEvent, CLogin,
            CMultiBlockUpdate, CPlayerInfoUpdate, CRemovePlayerInfo, CSetSelectedSlot,
            CSoundEffect, GameEvent, InitChat, PlayerAction, PlayerInfoFlags,
        },
        server::play::SChatMessage,
    },
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{CBlockEvent, CParticle, CSetEquipment},
};
use pumpkin_util::biome::{Precipitation, Weather as BiomeWeather};
use pumpkin_util::math::{get_section_cord, position::chunk_section_from_pos, vector2::Vector2};
use pumpkin_util::random::gameplay::{self, game_random};
use pumpkin_util::resource_location::ResourceLocation;
use pumpkin_util::text::{TextComponent, color::NamedColor};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_util::{
    Difficulty,
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
};
use pumpkin_world::chunk::{CHUNK_WIDTH, ChunkBlockEntity, LiveBlockEntity};
use pumpkin_world::world::{GetBlockError, WorldPortalExt};
use pumpkin_world::world_info::OVERWORLD_CLOCK;
use pumpkin_world::{
    CURRENT_BEDROCK_MC_VERSION, biome,
    chunk::{io::Dirtiable, palette::bedrock_water_state, unpack_offset_coordinates},
};
use pumpkin_world::{chunk::ChunkData, world::BlockAccessor};
use pumpkin_world::{chunk_step_min_len, tick_step_min_len};
use pumpkin_world::{
    level::Level,
    tick::{TickPriority, order},
};
pub use pumpkin_world::{world::BlockFlags, world_info::LevelData};
use scoreboard::Scoreboard;
use time::LevelTime;

pub mod block_placer;
pub mod border;
pub mod bossbar;
pub mod cat_spawner;
pub mod custom_bossbar;
pub mod dragon_fight;
pub mod end_podium;
pub mod entity_tracker;
pub mod environment;
pub mod natural_spawner;
pub mod patrol_spawner;
pub mod phantom_spawner;
mod player_touch;
pub(crate) use player_touch::pickup_area;
pub mod scoreboard;
pub mod sleep_status;
pub mod village_siege;
pub mod wandering_trader_spawner;
pub mod weather;

pub use environment::EnvironmentAttributes;
pub use pumpkin_data::environment_attribute::{Activity, MoonPhase};

use crate::plugin::PluginManager;
use crate::plugin::api::events::{Cancellable, Payload};
use crate::world::natural_spawner::{ChunkSpawns, SpawnState, spawn_for_chunk};
use crate::world::player_touch::touch_entities;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_world::chunk::ChunkHeightmapType::{self, MotionBlocking, WorldSurface};
use uuid::Uuid;
use weather::Weather;

const MAX_LIGHT_LEVEL: u8 = 15;
/// Vanilla `BlockEntity.components`, saved under this tag.
const BLOCK_ENTITY_COMPONENTS_TAG: &str = "components";
const LIGHTNING_ROD_SEARCH_RADIUS: i32 = 128;
/// The fewest entities a rayon job takes in the per-entity scans of the tick. Each entity costs
/// a few loads, so a smaller job costs less than waking a worker for it.
const ENTITY_SCAN_BATCH: usize = 512;
/// The fewest entities a rayon job takes when the tick plans entity islands. A reach report
/// costs several microseconds, so even a few dozen of them on one thread take longer than the
/// parallel island tick they plan.
const ENTITY_REACH_BATCH: usize = 4;
/// Reach reports taken at once while looking for the entity that ends an island run.
const ENTITY_REACH_SCAN: usize = 1024;
/// Shards of the maps the tick walks every tick. A walk locks every shard, and with dashmap's
/// default of four shards per CPU that costs more than the entries on many-core machines.
const TICK_SCANNED_MAP_SHARDS: usize = 32;
pub const MOON_BRIGHTNESS_PER_PHASE: [f32; 8] = [1.0, 0.75, 0.5, 0.25, 0.0, 0.25, 0.5, 0.75];

fn bedrock_chest_block_actor(state_id: BlockStateId, position: BlockPos) -> Option<NbtCompound> {
    crate::block::entities::chest_like_block_entity::build_chest_actor(position, state_id, None)
}

fn remove_invalid_pending_block_entities(chunk: &ChunkData) -> Vec<BlockPos> {
    let mut pending = chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let original_len = pending.len();
    pending.retain(|position, entry| {
        let relative = position.chunk_relative_position();
        let block = chunk
            .section
            .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
            .map(Block::from_state_id);
        let valid = matches!((block, entry.id()), (Some(block), Some(id)) if block_owns_block_entity(block, id));
        if !valid {
            debug!(
                ?position,
                block = ?block.map(|block| block.name),
                block_entity_id = ?entry.id(),
                "Dropping pending block entity that does not match its block"
            );
        }
        valid
    });
    let removed = original_len != pending.len();
    let positions = pending.keys().copied().collect();
    drop(pending);
    if removed {
        chunk.mark_dirty(true);
    }
    positions
}

use rustc_hash::{FxHashMap, FxHashSet};

impl PumpkinError for GetBlockError {
    fn is_kick(&self) -> bool {
        false
    }

    fn severity(&self) -> tracing::Level {
        tracing::Level::WARN
    }

    fn client_kick_reason(&self) -> Option<String> {
        None
    }
}

/// Represents a Minecraft world, containing entities, players, and the underlying level data.
///
/// Each dimension (Overworld, Nether, End) typically has its own `World`.
///
/// **Key Responsibilities:**
///
/// - Manages the `Level` instance for handling chunk-related operations.
/// - Stores and tracks active `Player` entities within the world.
/// - Provides a central hub for interacting with the world's entities and environment.
#[repr(C)]
pub struct World {
    /// Represents the World's Unique Identifier
    pub uuid: Uuid,
    /// The underlying level, responsible for chunk management and terrain generation.
    pub level: Arc<Level>,
    pub level_info: Arc<ArcSwap<LevelData>>,
    /// A map of active players within the world, keyed by their unique UUID.
    pub players: ArcSwap<Vec<Arc<Player>>>,
    /// A map of active entities within the world, keyed by their unique UUID.
    /// This does not include players.
    pub entities: ArcSwap<Vec<Arc<dyn EntityBase>>>,
    pub(crate) entity_index: Arc<EntityIndex>,
    island_schedule: std::sync::Mutex<entity_islands::Schedule>,
    /// How far target searches can find players during this tick's entity ticks.
    pub(crate) player_search: entity_islands::PlayerSearch,
    /// The mobs with game event listeners while island planning gathers the tick reaches.
    pub(crate) game_event_listeners: ArcSwapOption<Vec<(i32, BoundingBox)>>,
    /// Whether each chunk section holds a block that changes on contact, while island planning
    /// runs.
    pub(crate) contact_sections: ArcSwapOption<entity_islands::ContactSections>,
    /// Lookup-only entities (e.g. multipart-mob hitboxes): findable by id, never ticked or saved.
    pub lookup_only_entities: ArcSwap<Vec<Arc<dyn EntityBase>>>,
    /// The server's scoreboard, which every dimension shares like vanilla.
    pub scoreboard: Arc<std::sync::Mutex<Scoreboard>>,
    /// The world's worldborder, defining the playable area and controlling its expansion or contraction.
    pub worldborder: std::sync::Mutex<Worldborder>,
    /// The world's time, including counting ticks for weather, time cycles, and statistics.
    pub level_time: std::sync::Mutex<LevelTime>,
    /// `level_time.world_age`, readable without the lock. Hoppers, pistons and pathfinding read
    /// it every tick, from parallel entity islands too.
    game_time: AtomicI64,
    /// The type of dimension the world is in.
    pub dimension: Dimension,
    pub sea_level: i32,
    pub min_y: i32,
    /// The world's weather, including rain and thunder levels.
    pub weather: std::sync::Mutex<Weather>,
    pub sleep_status: std::sync::Mutex<sleep_status::SleepStatus>,
    /// Block Behaviour
    pub block_registry: Arc<BlockRegistry>,
    pub server: Weak<Server>,
    /// `server.plugin_manager`, so ticks can ask whether a plugin listens without upgrading
    /// `server`, whose reference count every ticking thread would write to.
    plugin_manager: std::sync::OnceLock<Arc<PluginManager>>,
    synced_block_event_queue: std::sync::Mutex<BlockEventQueue>,
    /// Vanilla `ServerLevel.handlingTick`. Per world, because worlds tick in parallel; commands
    /// run after all worlds ticked, so they never see it set.
    handling_tick: std::sync::atomic::AtomicBool,
    /// A map of unsent block changes, keyed by block position.
    unsent_block_changes: std::sync::Mutex<FxHashMap<BlockPos, BlockStateId>>,
    /// Persisted vanilla POI storage for portal and villager lookups.
    pub portal_poi: std::sync::Mutex<portal::PortalPoiStorage>,
    /// Held while a portal destination is searched for and built, so entities arriving at
    /// once share one new portal, as vanilla's single-threaded `PortalForcer` makes them.
    pub portal_forcer: tokio::sync::Mutex<()>,
    /// Active raids in this world.
    pub raids: std::sync::Mutex<raid::Raids>,
    /// Tickets for chunks held maps read before they were loaded.
    pub map_chunk_tickets: std::sync::Mutex<map::MapChunkTickets>,
    /// Vanilla `PhantomSpawner`; only ticked in the overworld.
    pub phantom_spawner: std::sync::Mutex<phantom_spawner::PhantomSpawner>,
    /// Vanilla `PatrolSpawner`; only ticked in the overworld.
    pub patrol_spawner: std::sync::Mutex<patrol_spawner::PatrolSpawner>,
    /// Vanilla `CatSpawner`; only ticked in the overworld.
    pub cat_spawner: std::sync::Mutex<cat_spawner::CatSpawner>,
    /// Vanilla `VillageSiege`; only ticked in the overworld.
    pub village_siege: std::sync::Mutex<village_siege::VillageSiege>,
    /// Vanilla `WanderingTraderSpawner`; only ticked in the overworld.
    pub wandering_trader_spawner:
        std::sync::Mutex<wandering_trader_spawner::WanderingTraderSpawner>,
    /// End Dragon fight manager (only present in `THE_END` dimension).
    pub dragon_fight: Option<std::sync::Mutex<dragon_fight::DragonFight>>,
    pub spawn_state: ArcSwap<SpawnState>,
    /// Vanilla `ServerChunkCache.spawnEnemies`: `spawn_mobs && spawn_monsters` as of the last
    /// [`Self::update_mob_spawning_flags`]. Vanilla only refreshes it at startup, on a difficulty
    /// change and when `spawn_monsters` is set, so turning `spawn_mobs` back on doesn't bring
    /// monsters back until then.
    spawn_enemies: std::sync::atomic::AtomicBool,
    pub active_chunks: RwLock<Arc<ActiveChunks>>,
    pub(crate) navigation_change_sequence: std::sync::atomic::AtomicU64,
    /// Entities spawned by ticking entities, with their sequential order.
    tick_spawns: std::sync::Mutex<Vec<(u64, i32)>>,
    active_chunk_tracker: std::sync::Mutex<ActiveChunkTracker>,
    pub forced_chunks: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    /// Vanilla tickets with a timeout and the ticks they have left (`Ticket.ticksLeft`).
    timed_tickets: std::sync::Mutex<FxHashMap<(Vector2<i32>, TimedTicketType), i64>>,
    /// Block entities indexed by chunk, so ticking only visits the currently
    /// active chunks instead of scanning every loaded block entity each tick.
    pub block_entities: DashMap<Vector2<i32>, FxHashMap<BlockPos, Arc<dyn BlockEntity>>>,
    /// The order block entities tick in, vanilla `Level.blockEntityTickers`.
    block_entity_tickers: block_entity_tickers::BlockEntityTickers,
    /// The positions in `block_entities` whose block entity listens to game events.
    pub(crate) block_listeners: game_event::BlockListenerRegistry,
    pending_block_entity_migrations: crossbeam::queue::SegQueue<Vector2<i32>>,
    /// Persistent custom data for the world (matching Bukkit's `PersistentDataHolder`)
    pub custom_data: std::sync::Mutex<NbtCompound>,
    /// Persistent custom data for block entities at specific positions
    pub custom_block_entity_data: DashMap<BlockPos, NbtCompound>,
    /// Saved tags of loaded block entities that they do not write back themselves. Saving
    /// puts them back unchanged so a world can go back to vanilla without losing them.
    unmodelled_block_entity_nbt: DashMap<BlockPos, NbtCompound>,
    pub(crate) encoded_chunk_cache: DashMap<Vector2<i32>, crate::net::chunk_sender::EncodedChunk>,
    /// Entity tracker responsible for tracking entity visibility and sending delta/status packets to watchers.
    pub entity_tracker: entity_tracker::EntityTracker,
}

#[derive(Clone, Copy)]
pub(crate) enum BlockBreakingProgress {
    Start { stage: i32, speed: f32 },
    Update { stage: i32, speed: Option<f32> },
    Stop,
}

impl PartialEq for World {
    fn eq(&self, other: &Self) -> bool {
        self.uuid == other.uuid
    }
}

impl Eq for World {}

impl World {
    const TAB_LIST_ADD_FLAGS: u8 = PlayerInfoFlags::ADD_PLAYER.bits()
        | PlayerInfoFlags::UPDATE_LISTED.bits()
        | PlayerInfoFlags::UPDATE_GAME_MODE.bits()
        | PlayerInfoFlags::UPDATE_LATENCY.bits()
        | PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits()
        | PlayerInfoFlags::UPDATE_HAT.bits();

    #[must_use]
    pub fn is_flat(&self) -> bool {
        // Vanilla ServerLevel.isFlat uses the Overworld generator for every dimension.
        self.level_info
            .load()
            .world_gen_settings
            .dimensions
            .get(Dimension::OVERWORLD.minecraft_name)
            .is_some_and(|dimension| dimension.generator.generator_type == "minecraft:flat")
    }

    pub async fn get_block_state_id_async(&self, position: &BlockPos) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .get_or_fetch_chunk(chunk_coordinate, |chunk| {
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .unwrap_or(Block::AIR.default_state.id)
            })
            .await
    }

    pub async fn get_block_state_async(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id_async(position).await;
        BlockState::from_id(id)
    }

    pub async fn get_heightmap_height_async(
        &self,
        height_map: ChunkHeightmapType,
        x: i32,
        z: i32,
    ) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .get_or_fetch_chunk(chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .await
    }

    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn load(
        level: Arc<Level>,
        level_info: Arc<ArcSwap<LevelData>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
    ) -> Self {
        // TODO
        let generation_settings = NoiseSettings::from_dimension(&dimension);
        let mut level_time = LevelTime::new();
        let info = level_info.load();
        // A world that keeps a clock of its own (the End) starts from that clock's saved time.
        let day_time = match dimension.default_clock {
            Some(clock) if clock != OVERWORLD_CLOCK => {
                info.other_clocks.get(clock).copied().unwrap_or(0)
            }
            _ => info.day_time,
        };
        level_time.load_from(day_time, info.game_time);
        // Vanilla `ServerLevel.prepareWeather`, only for dimensions that have weather.
        let weather = if dimension.has_skylight && !dimension.has_ceiling {
            Weather::loaded(
                info.clear_weather_time,
                info.rain_time,
                info.thunder_time,
                info.raining,
                info.thundering,
            )
        } else {
            Weather::new()
        };
        let spawn_enemies = info.game_rules.spawn_mobs && info.game_rules.spawn_monsters;
        drop(info);

        // Load portal POI from disk (PoiStorage::new automatically loads from disk if files exist)
        let portal_poi = portal::PortalPoiStorage::new(level.level_folder.poi_folder.clone());
        let dragon_fight =
            (dimension.minecraft_name == Dimension::THE_END.minecraft_name).then(|| {
                let origin = BlockPos::new(0, 0, 0);
                let fight = pumpkin_world::world_info::data_files::read_saved_data(
                    &level.level_folder.dim_folder,
                    "minecraft",
                    "ender_dragon_fight",
                )
                .map_or_else(
                    || dragon_fight::DragonFight::new_with_seed(level.seed.0, origin),
                    |saved| dragon_fight::DragonFight::load(level.seed.0, origin, &saved),
                );
                std::sync::Mutex::new(fight)
            });

        let custom_data_path = level
            .level_folder
            .root_folder
            .join("pumpkin_custom_data.nbt");
        let custom_data = if custom_data_path.exists()
            && let Ok(bytes) = std::fs::read(&custom_data_path)
            && let Ok(nbt) = pumpkin_nbt::Nbt::read_unnamed(
                &mut pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut std::io::Cursor::new(
                    bytes,
                )),
            ) {
            nbt.root_tag
        } else {
            NbtCompound::new()
        };

        if let Some(server_arc) = server.upgrade() {
            let _ = level.rt_handle.set(server_arc.runtime.clone());
        }

        let data_dir = pumpkin_world::world_info::data_files::minecraft_data_dir(
            &level.level_folder.dim_folder,
        );
        let wandering_trader_spawner = std::sync::Mutex::new(
            wandering_trader_spawner::WanderingTraderSpawner::new(&level.level_folder.root_folder),
        );
        let worldborder = pumpkin_world::world_info::data_files::read_world_border(&data_dir)
            .map_or_else(
                || Worldborder::new(0.0, 0.0, 5.999_996_8E7, 0, 5, 300),
                |saved| Worldborder::from_saved(&saved),
            );
        let raids = pumpkin_world::world_info::data_files::read_saved_data(
            &level.level_folder.dim_folder,
            "minecraft",
            "raids",
        )
        .map_or_else(raid::Raids::default, |data| raid::Raids::from_nbt(&data));
        let forced_chunks: FxHashSet<Vector2<i32>> =
            pumpkin_world::world_info::data_files::read_forced_chunks(&data_dir)
                .into_iter()
                .map(|(x, z)| Vector2::new(x, z))
                .collect();
        // Vanilla `TicketStorage` keeps portal tickets across restarts with the ticks they
        // have left.
        let timed_tickets: FxHashMap<(Vector2<i32>, TimedTicketType), i64> =
            pumpkin_world::world_info::data_files::read_portal_tickets(&data_dir)
                .into_iter()
                .map(|(x, z, ticks_left)| {
                    ((Vector2::new(x, z), TimedTicketType::Portal), ticks_left)
                })
                .collect();
        if !forced_chunks.is_empty() || !timed_tickets.is_empty() {
            use pumpkin_world::chunk_system::ChunkLoading;
            let mut chunk_loading = level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for pos in &forced_chunks {
                chunk_loading.add_force_ticket(*pos);
            }
            for &(pos, ticket_type) in timed_tickets.keys() {
                chunk_loading.add_ticket(
                    pos,
                    ChunkLoading::FULL_CHUNK_LEVEL - ticket_type.radius() as i8,
                );
            }
            chunk_loading.send_change();
        }

        Self {
            uuid: Uuid::new_v4(),
            level,
            level_info,
            players: ArcSwap::new(Arc::new(Vec::new())),
            entities: ArcSwap::new(Arc::new(Vec::new())),
            entity_index: Arc::default(),
            island_schedule: std::sync::Mutex::default(),
            player_search: entity_islands::PlayerSearch::default(),
            game_event_listeners: ArcSwapOption::empty(),
            contact_sections: ArcSwapOption::empty(),
            lookup_only_entities: ArcSwap::new(Arc::new(Vec::new())),
            scoreboard: server
                .upgrade()
                .map(|server| server.scoreboard.clone())
                .unwrap_or_default(),
            worldborder: std::sync::Mutex::new(worldborder),
            game_time: AtomicI64::new(level_time.world_age),
            level_time: std::sync::Mutex::new(level_time),
            dimension,
            weather: std::sync::Mutex::new(weather),
            sleep_status: std::sync::Mutex::default(),
            block_registry,
            sea_level: generation_settings.sea_level,
            min_y: i32::from(generation_settings.shape.min_y),
            synced_block_event_queue: std::sync::Mutex::new(BlockEventQueue::default()),
            handling_tick: std::sync::atomic::AtomicBool::new(false),
            unsent_block_changes: std::sync::Mutex::new(FxHashMap::default()),
            portal_poi: std::sync::Mutex::new(portal_poi),
            portal_forcer: tokio::sync::Mutex::new(()),
            raids: std::sync::Mutex::new(raids),
            map_chunk_tickets: std::sync::Mutex::default(),
            phantom_spawner: std::sync::Mutex::default(),
            patrol_spawner: std::sync::Mutex::default(),
            cat_spawner: std::sync::Mutex::default(),
            village_siege: std::sync::Mutex::default(),
            wandering_trader_spawner,
            dragon_fight,
            spawn_state: ArcSwap::new(Arc::new(SpawnState::empty())),
            spawn_enemies: std::sync::atomic::AtomicBool::new(spawn_enemies),
            active_chunks: RwLock::new(Arc::default()),
            navigation_change_sequence: std::sync::atomic::AtomicU64::new(0),
            tick_spawns: std::sync::Mutex::new(Vec::new()),
            active_chunk_tracker: std::sync::Mutex::new(ActiveChunkTracker::default()),
            forced_chunks: std::sync::Mutex::new(forced_chunks),
            timed_tickets: std::sync::Mutex::new(timed_tickets),
            server,
            plugin_manager: std::sync::OnceLock::new(),
            block_entities: DashMap::with_shard_amount(TICK_SCANNED_MAP_SHARDS),
            block_entity_tickers: block_entity_tickers::BlockEntityTickers::default(),
            block_listeners: game_event::BlockListenerRegistry::default(),
            pending_block_entity_migrations: crossbeam::queue::SegQueue::new(),
            custom_data: std::sync::Mutex::new(custom_data),
            custom_block_entity_data: DashMap::new(),
            unmodelled_block_entity_nbt: DashMap::new(),
            encoded_chunk_cache: DashMap::new(),
            entity_tracker: entity_tracker::EntityTracker::new(),
        }
    }

    /// Vanilla `TicketStorage.addTicketWithRadius` for a ticket type with a timeout: adding one
    /// that is already there resets its timer.
    pub fn add_timed_ticket(&self, ticket_type: TimedTicketType, pos: Vector2<i32>) {
        use pumpkin_world::chunk_system::ChunkLoading;
        let mut tickets = self
            .timed_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tickets
            .insert((pos, ticket_type), ticket_type.timeout())
            .is_none()
        {
            let mut loading = self
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.add_ticket(
                pos,
                ChunkLoading::FULL_CHUNK_LEVEL - ticket_type.radius() as i8,
            );
            loading.send_change();
        }
    }

    /// Vanilla `TicketStorage.purgeStaleTickets`: timed tickets count down while their chunk is
    /// loaded and go once they run out.
    fn purge_stale_tickets(&self) {
        use pumpkin_world::chunk_system::ChunkLoading;
        let mut tickets = self
            .timed_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tickets.is_empty() {
            return;
        }
        let mut expired = Vec::new();
        tickets.retain(|&(pos, ticket_type), ticks_left| {
            if !self.level.is_chunk_loaded(&pos) {
                return true;
            }
            *ticks_left -= 1;
            if *ticks_left < 0 {
                expired.push((pos, ticket_type));
                return false;
            }
            true
        });
        drop(tickets);
        if expired.is_empty() {
            return;
        }
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, ticket_type) in expired {
            loading.remove_ticket(
                pos,
                ChunkLoading::FULL_CHUNK_LEVEL - ticket_type.radius() as i8,
            );
        }
        loading.send_change();
    }

    /// The forced and timed tickets that simulate chunks.
    fn simulation_tickets(&self) -> FxHashSet<SimulationTicket> {
        let mut tickets: FxHashSet<SimulationTicket> = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|&pos| SimulationTicket::forced(pos))
            .collect();
        tickets.extend(
            self.timed_tickets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .keys()
                .map(|&(center, ticket_type)| SimulationTicket {
                    center,
                    radius: ticket_type.radius(),
                }),
        );
        tickets
    }

    pub fn update_active_chunks(self: &Arc<Self>) {
        let sim_dist = self.server.upgrade().map_or(10, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        }) as i32;
        let players = self.players.load();
        let tickets = self.simulation_tickets();
        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut active_chunks = self
            .active_chunks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut newly_block_ticking = Vec::new();
        let mut migrations = Vec::new();
        let mut current_players = FxHashSet::default();

        let spectators_generate_chunks =
            self.level_info.load().game_rules.spectators_generate_chunks;

        for player in players.iter() {
            if player.is_spectator() && !spectators_generate_chunks {
                continue;
            }
            let id = player.gameprofile.id;
            current_players.insert(id);
            tracker.update_player(
                id,
                ActivePlayerArea {
                    center: player.ticket_center(),
                    simulation_distance: sim_dist,
                },
                Arc::make_mut(&mut active_chunks),
                &mut newly_block_ticking,
            );
        }
        let removed_players: Vec<_> = tracker
            .players
            .keys()
            .filter(|id| !current_players.contains(id))
            .copied()
            .collect();
        for id in removed_players {
            tracker.remove_player(id, Arc::make_mut(&mut active_chunks));
        }
        let (tickets_added, tickets_removed) = tracker.sync_tickets(
            &tickets,
            Arc::make_mut(&mut active_chunks),
            &mut newly_block_ticking,
        );

        for pos in newly_block_ticking {
            if self.level.is_chunk_loaded(&pos) && tracker.loaded_block_ticking_chunks.insert(pos) {
                tracker.ticking_tasks.push_back(pos);
            }
        }
        let mut newly_loaded = Vec::new();
        for change in self.level.loaded_chunk_changes() {
            match change {
                pumpkin_world::level::LoadedChunkChange::Loaded(pos) => {
                    newly_loaded.push(pos);
                    if active_chunks.block_ticking.contains(&pos)
                        && self.level.is_chunk_loaded(&pos)
                        && tracker.loaded_block_ticking_chunks.insert(pos)
                    {
                        tracker.ticking_tasks.push_back(pos);
                    }
                }
                pumpkin_world::level::LoadedChunkChange::Unloaded(pos) => {
                    if !self.level.is_chunk_loaded(&pos) {
                        tracker.loaded_block_ticking_chunks.remove(&pos);
                        Arc::make_mut(&mut active_chunks).ticking.remove(&pos);
                    }
                }
            }
        }
        tracker.requeue_waiting_ticking_tasks(|pos| self.level.is_chunk_ticking_ready(pos));
        let mut pending_migrations = FxHashSet::default();
        while let Some(pos) = self.pending_block_entity_migrations.pop() {
            pending_migrations.insert(pos);
        }
        // Chunks that aren't ticking yet migrate when their ticking task runs.
        for pos in pending_migrations {
            if active_chunks.ticking.contains(&pos) && self.level.is_chunk_loaded(&pos) {
                migrations.push(pos);
            }
        }
        drop(active_chunks);
        drop(tracker);
        self.update_ticket_entity_chunks(&tickets_added, &tickets_removed);
        for pos in migrations {
            self.post_process_generation(pos);
            self.migrate_pending_block_entities(pos);
        }
        for pos in newly_loaded {
            self.level.light_engine.check_pending(pos);
            self.register_chunk_pois(pos);
            self.add_world_gen_chunk_entities(pos);
        }
    }

    /// Vanilla `ChunkMap.prepareTickingChunk`'s main thread task for the next chunk that became
    /// block ticking: post-processes it, then lets it tick (`startTickingChunk`). Vanilla runs
    /// these one at a time between ticks while the server has time. Returns whether a task ran.
    pub fn run_ticking_chunk_task(self: &Arc<Self>) -> bool {
        let pos = {
            let mut tracker = self
                .active_chunk_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active_chunks = self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                let Some(pos) = tracker.ticking_tasks.pop_front() else {
                    return false;
                };
                // Left block ticking or unloaded since, or queued again after leaving.
                if !tracker.loaded_block_ticking_chunks.contains(&pos)
                    || active_chunks.ticking.contains(&pos)
                {
                    continue;
                }
                if !self.level.is_chunk_ticking_ready(&pos) {
                    tracker.ticking_tasks_waiting.insert(pos);
                    continue;
                }
                break pos;
            }
        };
        self.post_process_generation(pos);
        self.migrate_pending_block_entities(pos);
        let tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tracker.loaded_block_ticking_chunks.contains(&pos) {
            let mut active_chunks = self
                .active_chunks
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::make_mut(&mut active_chunks).ticking.insert(pos);
        }
        true
    }

    /// Vanilla `PoiManager.checkConsistencyWithBlocks` for a chunk that just became full:
    /// registers the POIs of its blocks, keeping the tickets of records that still match.
    pub(crate) fn register_chunk_pois(&self, chunk_pos: Vector2<i32>) {
        let Some(sections) = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| poi_scan::collect_chunk(chunk))
        else {
            return;
        };
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (section, found) in sections {
            storage.refresh_section(section, &found);
        }
    }

    pub fn get_lighting_config(&self) -> LightingEngineConfig {
        self.server
            .upgrade()
            .map(|s| s.advanced_config.world.lighting)
            .unwrap_or_default()
    }

    /// Get the world folder name (e.g., `world`, `world_nether`, `world_the_end`).
    /// Falls back to "world" if the name cannot be determined.
    pub fn get_world_name(&self) -> &str {
        self.level
            .level_folder
            .root_folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("world")
    }

    /// Returns the configured shared world spawn block position and rotation.
    #[must_use]
    pub fn get_spawn_location(&self) -> (BlockPos, f32, f32) {
        let level_info = self.level_info.load();
        (
            BlockPos::new(level_info.spawn_x, level_info.spawn_y, level_info.spawn_z),
            level_info.spawn_yaw,
            level_info.spawn_pitch,
        )
    }

    #[must_use]
    pub fn is_in_spawn_protection(&self, player: &Player, position: &BlockPos) -> bool {
        if player.permission_lvl.load() == pumpkin_util::permission::PermissionLvl::Four {
            return false;
        }

        let Some(server) = self.server.upgrade() else {
            return false;
        };

        let radius = server.basic_config.spawn_protection;
        if radius == 0 {
            return false;
        }

        let radius = i32::try_from(radius).unwrap_or(i32::MAX);
        let spawn = self.get_spawn_location().0;
        let dx = (spawn.0.x - position.0.x).abs();
        let dz = (spawn.0.z - position.0.z).abs();

        dx <= radius && dz <= radius
    }

    /// Vanilla `ServerLevel.mayInteract` for a player: outside spawn protection and inside the
    /// world border.
    #[must_use]
    pub fn may_interact(&self, player: &Player, position: &BlockPos) -> bool {
        !self.is_in_spawn_protection(player, position)
            && self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(f64::from(position.0.x), f64::from(position.0.z))
    }

    /// Starts updating the light changed during this tick on another thread, like vanilla
    /// `ThreadedLevelLightEngine.tryScheduleUpdate` while the server waits for the next tick.
    pub fn schedule_light_updates(&self, pool: &rayon::ThreadPool) {
        self.level
            .light_engine
            .try_schedule_update(&self.level, pool);
    }

    pub async fn shutdown(&self) {
        self.level.light_engine.run_queued_checks(&self.level);
        let entities = self.entities.load_full();
        self.save_entities_by_chunk(&entities, self.level.live_entity_chunk_positions())
            .await;

        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }
        self.save_world_border();
        self.save_chunk_tickets();
        self.save_raids();
        self.save_dragon_fight();

        // Save portal POI to disk
        let save_result = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_all();
        if let Err(e) = save_result {
            error!("Failed to save portal POI: {e}");
        }

        self.level.shutdown().await;
    }

    /// Writes `entities` into the saved data of the chunks they are in. A live chunk is
    /// rebuilt from scratch, so `snapshot_chunks` lists the live chunks that must be rewritten
    /// even when nothing is left in them; a chunk that never went live keeps its records.
    async fn save_entities_by_chunk(
        &self,
        entities: &[Arc<dyn EntityBase>],
        snapshot_chunks: impl IntoIterator<Item = Vector2<i32>>,
    ) {
        let mut groups: FxHashMap<Vector2<i32>, Vec<NbtCompound>> = FxHashMap::default();
        for entity in entities {
            let base_entity = entity.get_entity();
            if base_entity.is_removed() || is_saved_as_passenger(entity.as_ref()) {
                continue;
            }
            let mut nbt = NbtCompound::new();
            entity.write_nbt(&mut nbt);
            groups
                .entry(base_entity.chunk_pos.load())
                .or_default()
                .push(nbt);
        }
        for pos in snapshot_chunks {
            groups.entry(pos).or_default();
        }

        for (pos, records) in groups {
            let chunk = if records.is_empty() {
                let Some(chunk) = self.level.get_entity_chunk_sync(&pos) else {
                    continue;
                };
                chunk
            } else {
                self.level.get_entity_chunk(pos).await
            };
            let live = chunk.live.load(Relaxed);
            if !live && records.is_empty() {
                continue;
            }
            let mut data = chunk
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            merge_entity_records(&mut data, live, records);
            drop(data);
            chunk.mark_dirty(true);
        }
    }

    /// Serializes the live block entities of a chunk back into that chunk's block
    /// entity data. The live map is the source of truth while a chunk is loaded -
    /// `get_block_entity` takes the saved NBT out of the chunk when it wakes an
    /// entity up - so this has to run before the chunk is dropped, or everything
    /// the entity did since it was loaded is lost.
    fn save_block_entities(&self, chunk_pos: Vector2<i32>) {
        let Some(block_entities) = self
            .block_entities
            .get(&chunk_pos)
            .map(|chunk_block_entities| chunk_block_entities.values().cloned().collect::<Vec<_>>())
        else {
            return;
        };

        for block_entity in block_entities {
            let nbt = self.saved_block_entity_nbt(block_entity.as_ref());
            self.add_block_entity_nbt(block_entity.get_position(), &nbt);
        }
    }

    /// Vanilla keeps the persistent tickets, `/forceload` chunks and portal tickets, in each
    /// dimension's `chunk_tickets.dat`.
    fn save_chunk_tickets(&self) {
        let forced: Vec<(i32, i32)> = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|pos| (pos.x, pos.y))
            .collect();
        let portal: Vec<(i32, i32, i64)> = self
            .timed_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|((_, ticket_type), _)| *ticket_type == TimedTicketType::Portal)
            .map(|(&(pos, _), &ticks_left)| (pos.x, pos.y, ticks_left))
            .collect();
        let data_dir = pumpkin_world::world_info::data_files::minecraft_data_dir(
            &self.level.level_folder.dim_folder,
        );
        if let Err(e) = pumpkin_world::world_info::data_files::write_chunk_tickets(
            &data_dir,
            forced,
            portal,
            pumpkin_world::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
        ) {
            error!("Failed to save the chunk tickets: {e}");
        }
    }

    /// Vanilla saves the End's dragon fight in `ender_dragon_fight.dat`.
    fn save_dragon_fight(&self) {
        let Some(fight) = &self.dragon_fight else {
            return;
        };
        let data = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_nbt();
        if let Err(e) = pumpkin_world::world_info::data_files::write_saved_data(
            &self.level.level_folder.dim_folder,
            "minecraft",
            "ender_dragon_fight",
            data,
            pumpkin_world::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
        ) {
            error!("Failed to save the dragon fight: {e}");
        }
    }

    /// Vanilla saves each dimension's raids in its own `raids.dat`.
    fn save_raids(&self) {
        let data = self
            .raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_nbt();
        if let Err(e) = pumpkin_world::world_info::data_files::write_saved_data(
            &self.level.level_folder.dim_folder,
            "minecraft",
            "raids",
            data,
            pumpkin_world::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
        ) {
            error!("Failed to save the raids: {e}");
        }
    }

    /// Vanilla saves each dimension's border in its own `world_border.dat`.
    fn save_world_border(&self) {
        let saved = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_saved();
        let data_dir = pumpkin_world::world_info::data_files::minecraft_data_dir(
            &self.level.level_folder.dim_folder,
        );
        if let Err(e) = pumpkin_world::world_info::data_files::write_world_border(
            &data_dir,
            &saved,
            pumpkin_world::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
        ) {
            error!("Failed to save the world border: {e}");
        }
    }

    /// The NBT a block entity is saved with.
    fn saved_block_entity_nbt(&self, block_entity: &dyn BlockEntity) -> NbtCompound {
        let position = block_entity.get_position();
        saved_block_entity_nbt(
            block_entity,
            self.custom_block_entity_data
                .get(&position)
                .as_deref()
                .filter(|custom_data| !custom_data.is_empty()),
            self.unmodelled_block_entity_nbt.get(&position).as_deref(),
        )
    }

    /// Broadcasts an entity status update / event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastEntityEvent(entity, event)`.
    pub fn broadcast_entity_event(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        let je_packet = CEntityStatus::new(entity.entity_id, java_status as i8);
        if bedrock_status == ActorEventID::None {
            self.send_to_tracking_players_and_self(entity, &je_packet);
        } else {
            let be_packet = SActorEvent {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: bedrock_status,
                data: VarInt(0),
                fire_at_position: None,
            };
            self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
        }
    }

    /// Broadcasts a damage event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastDamageEvent(entity, source)`.
    pub fn broadcast_damage_event(
        &self,
        entity: &Entity,
        damage_type_id: i32,
        source_entity_id: Option<i32>,
        cause_entity_id: Option<i32>,
        position: Option<Vector3<f64>>,
    ) {
        let je_packet = CDamageEvent::new(
            entity.entity_id.into(),
            damage_type_id.into(),
            source_entity_id.map(Into::into),
            cause_entity_id.map(Into::into),
            position,
        );
        self.send_to_tracking_players_and_self(entity, &je_packet);
    }

    /// Sends an entity status update to all players tracking the specified entity.
    pub fn send_entity_status(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        self.broadcast_entity_event(entity, java_status, bedrock_status);
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, entity: &Entity, packet: &P) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players(packet, self);
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_bedrock(packet, self);
        }
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_editioned(je_packet, be_packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self(packet, self);
        } else if let Some(player) = self.get_player_by_id(entity.entity_id) {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self_editioned(je_packet, be_packet, self);
        } else if let Some(player) = self.get_player_by_id(entity.entity_id) {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        entity: &Entity,
        packet: &P,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered(packet, self, filter);
        }
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered_editioned(je_packet, be_packet, self, filter);
        }
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity: &Entity) -> bool {
        self.entity_tracker
            .is_tracked_by_any_player(entity.entity_id)
    }

    /// Vanilla `Level.setSpawnSettings(isSpawningMonsters())`.
    pub fn update_mob_spawning_flags(&self) {
        let level_info = self.level_info.load();
        self.spawn_enemies.store(
            level_info.game_rules.spawn_mobs && level_info.game_rules.spawn_monsters,
            Relaxed,
        );
    }

    pub fn set_difficulty(&self, difficulty: Difficulty) {
        let current_info = self.level_info.load();
        let mut new_info = (**current_info).clone();
        new_info.difficulty = difficulty;
        self.level_info.store(Arc::new(new_info));
    }

    pub fn get_game_rule(&self, rule: &GameRule) -> GameRuleValue<i64, bool> {
        let level_info = self.level_info.load();
        match level_info.game_rules.get(rule) {
            GameRuleValue::Int(v) => GameRuleValue::Int(*v),
            GameRuleValue::Bool(v) => GameRuleValue::Bool(*v),
        }
    }

    pub fn set_game_rule(&self, rule: &GameRule, value: GameRuleValue<i64, bool>) {
        let bool_value = match value {
            GameRuleValue::Bool(value) => Some(value),
            GameRuleValue::Int(_) => None,
        };
        let current_info = self.level_info.load();
        let mut new_info = (**current_info).clone();
        match (new_info.game_rules.get_mut(rule), value) {
            (GameRuleValue::Int(target), GameRuleValue::Int(val)) => {
                *target = val;
            }
            (GameRuleValue::Bool(target), GameRuleValue::Bool(val)) => {
                *target = val;
            }
            _ => {}
        }
        self.level_info.store(Arc::new(new_info));
        // `MinecraftServer.onGameRuleChanged`.
        if let Some(value) = bool_value
            && let Some(server) = self.server.upgrade()
        {
            server.on_bool_game_rule_changed(rule, value);
        }
        // Vanilla sends every clock to every player when the rule changes.
        if *rule == GameRule::AdvanceTime
            && let Some(server) = self.server.upgrade()
        {
            for world in server.worlds.load().iter() {
                if server
                    .clock_world(world)
                    .is_some_and(|owner| Arc::ptr_eq(&owner, world))
                {
                    world.clock_changed();
                }
            }
        }
    }

    /// Vanilla `ServerLevel.blockEvent` for the block at `pos`. Like vanilla's set of block
    /// events, an event that is already queued isn't queued again.
    pub fn add_synced_block_event(&self, pos: BlockPos, r#type: u8, data: u8) {
        let event = BlockEvent {
            pos,
            block: self.get_block(&pos).id,
            r#type,
            data,
        };
        self.synced_block_event_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }

    /// Whether this world is running its weather, scheduled ticks, chunk ticks or block events.
    #[must_use]
    pub fn is_handling_tick(&self) -> bool {
        self.handling_tick.load(Relaxed)
    }

    /// Vanilla `runBlockEvents`: runs queued block events until none are left, including the
    /// ones the events themselves queue.
    pub fn flush_synced_block_events(self: &Arc<Self>) {
        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Vanilla `runBlockEvents` holds events outside block ticking chunks for a later tick.
        let mut to_reschedule = Vec::new();
        // One event at a time, like vanilla's `removeFirst`, so an event queued again while
        // its earlier copy is still waiting runs once. The lock is released while it runs.
        loop {
            let event = self
                .synced_block_event_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            let Some(event) = event else {
                break;
            };
            self.run_block_event(&event, &active_chunks, &mut to_reschedule);
        }
        if !to_reschedule.is_empty() {
            let mut queue = self
                .synced_block_event_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for event in to_reschedule {
                queue.push(event);
            }
        }
    }

    fn run_block_event(
        self: &Arc<Self>,
        event: &BlockEvent,
        active_chunks: &ActiveChunks,
        to_reschedule: &mut Vec<BlockEvent>,
    ) {
        if !active_chunks
            .block_ticking
            .contains(&event.pos.chunk_position())
        {
            to_reschedule.push(event.clone());
            return;
        }
        // Vanilla `doBlockEvent`: only the block that queued the event runs it.
        let block = self.get_block(&event.pos);
        if block.id != event.block
            || !self.block_registry.on_synced_block_event(
                block,
                self,
                &event.pos,
                event.r#type,
                event.data,
            )
        {
            return;
        }
        self.broadcast_to_chunk_editioned(
            event.pos.chunk_position(),
            &CBlockEvent::new(
                event.pos,
                event.r#type,
                event.data,
                VarInt(block.id.as_u16() as i32),
            ),
            &CBedrockBlockEvent {
                block_position: event.pos,
                event_type: event.r#type.into(),
                event_value: event.data.into(),
            },
        );
    }

    pub fn broadcast_java_clients<'a, P: ClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a JavaClient>,
    ) {
        let mut packet_data = None;
        for recipient in recipients {
            let data = match &packet_data {
                Some(data) => data,
                None => {
                    match JavaClient::serialize_packet_for_version(packet, CURRENT_MC_VERSION) {
                        Ok(data) => packet_data.insert(data),
                        Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => return,
                        Err(err) => {
                            error!(
                                "Failed to serialize packet {} for version {:?}: {}",
                                std::any::type_name::<P>(),
                                CURRENT_MC_VERSION,
                                err
                            );
                            return;
                        }
                    }
                }
            };
            recipient.try_enqueue_packet(data.clone());
        }
    }

    pub(crate) fn broadcast_java_players<'a, P: ClientPacket>(
        packet: &P,
        players: impl Iterator<Item = &'a Arc<Player>>,
    ) {
        Self::broadcast_java_clients(
            packet,
            players.filter_map(|player| match player.client.as_ref() {
                ClientPlatform::Java(java_client) => Some(java_client),
                ClientPlatform::Bedrock(_) => None,
            }),
        );
    }

    fn broadcast_bedrock_grouped<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
    ) {
        for recipient in recipients {
            match recipient.serialize_packet(packet) {
                Ok(packet_data) => recipient.try_enqueue_packet(packet_data),
                Err(err) => {
                    error!(
                        "Failed to serialize bedrock packet {}: {}",
                        std::any::type_name::<P>(),
                        err
                    );
                }
            }
        }
    }

    /// Broadcasts a packet to all connected players within the world.
    /// Please avoid this as we want to replace it with `broadcast_editioned`
    ///
    /// Sends the specified packet to every player currently logged in to the world.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_all<P: ClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(packet, players.iter());
    }

    pub fn broadcast_bedrock_all<P: BClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_bedrock_grouped(
            packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) => None,
            }),
        );
    }

    pub fn broadcast_system_message(&self, message: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(message, overlay);
        let be_packet = Self::component_to_bedrock_text(message);
        self.broadcast_editioned(&je_packet, &be_packet);
    }

    fn component_to_bedrock_text(message: &TextComponent) -> SText<'static> {
        match &*message.0.content {
            pumpkin_util::text::TextContent::Translate {
                translate,
                bedrock_translate,
                with,
            } => {
                let key = bedrock_translate.as_deref().unwrap_or(translate.as_ref());
                let parameters = with
                    .iter()
                    .map(pumpkin_util::text::TextComponentBase::to_bedrock_string)
                    .collect();
                SText::translation(key.to_string(), parameters)
            }
            _ => SText::system_message(
                message
                    .0
                    .to_bedrock_legacy(pumpkin_util::translation::Locale::EnUs),
            ),
        }
    }

    pub fn broadcast_message(
        &self,
        message: &TextComponent,
        sender_name: &TextComponent,
        chat_type: u8,
        target_name: Option<&TextComponent>,
    ) {
        let be_packet = SText::new(message.clone().get_text(), sender_name.clone().get_text());
        let je_packet =
            CDisguisedChatMessage::new(message, (chat_type + 1).into(), sender_name, target_name);

        self.broadcast_editioned(&je_packet, &be_packet);
    }

    // This should replace broadcast_packet_all at some point
    pub fn broadcast_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        Self::broadcast_java_players(je_packet, players.iter());
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) => None,
            }),
        );
    }

    pub fn broadcast_chat_message(
        &self,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&Player) -> bool,
        sender_player: Option<&Arc<Player>>,
        chat_type: VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        let tracked = crate::net::chat::OutgoingChatMessage::create(message.clone());
        let mut was_fully_filtered = false;

        let players = self.players.load();
        for player in players.iter() {
            let filtered = is_filtered(player);
            tracked.send_to_player(player, filtered, chat_type, sender_name, target_name);
            was_fully_filtered |= filtered && message.is_fully_filtered();
        }

        if was_fully_filtered && let Some(sender) = sender_player {
            let filter_notice =
                TextComponent::translate(pumpkin_data::translation::java::CHAT_FILTERED_FULL, [])
                    .color_named(pumpkin_util::text::color::NamedColor::Red)
                    .italic();
            sender.send_system_message(&filter_notice);
        }
    }

    pub fn broadcast_secure_player_chat(
        &self,
        sender: &Arc<Player>,
        chat_message: &SChatMessage<'_>,
        decorated_message: &TextComponent,
    ) {
        let messages_sent: i32 = sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent;
        let sender_last_seen = {
            let cache = sender
                .signature_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.last_seen.as_ref().to_vec()
        };

        let link = crate::net::chat::SignedMessageLink::new(
            messages_sent,
            sender.gameprofile.id,
            Uuid::nil(),
        );
        let signed_body = crate::net::chat::SignedMessageBody::new(
            chat_message.message.to_string(),
            chat_message.timestamp,
            chat_message.salt,
            sender_last_seen,
        );
        let player_chat_msg = crate::net::chat::PlayerChatMessage::new(
            link,
            chat_message.signature.map(std::convert::Into::into),
            signed_body,
            Some(decorated_message.clone()),
            crate::net::chat::FilterMask::PassThrough,
        );

        self.broadcast_chat_message(
            &player_chat_msg,
            Player::is_text_filtering_enabled,
            Some(sender),
            (RAW + 1).into(),
            &TextComponent::empty(),
            None,
        );

        sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent += 1;
    }

    pub fn broadcast_packet_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        Self::broadcast_java_players(
            je_packet,
            players
                .iter()
                .filter(|p| !except.contains(&p.gameprofile.id)),
        );
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| {
                if except.contains(&p.gameprofile.id) {
                    return None;
                }
                match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) => None,
                }
            }),
        );
    }

    /// Broadcasts a packet to all connected players within the world, excluding the specified players.
    ///
    /// Sends the specified packet to every player currently logged in to the world, excluding the players listed in the `except` parameter.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_except<P: ClientPacket>(&self, except: &[uuid::Uuid], packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(
            packet,
            players
                .iter()
                .filter(|candidate| !except.contains(&candidate.gameprofile.id)),
        );
    }

    pub fn spawn_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
    ) {
        for player in self.players.load().iter() {
            player.spawn_particle(position, offset, max_speed, particle_count, particle);
        }
    }

    /// Spawns `minecraft:block` particles textured like the given block state.
    pub fn spawn_block_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        state_id: u16,
    ) {
        let mut data = Vec::new();
        if VarInt(i32::from(state_id)).encode(&mut data).is_err() {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            (pumpkin_data::particle::Particle::Block.to_id() as i32).into(),
            &data,
        );
        self.broadcast_packet_all(&packet);
    }

    pub fn play_sound(&self, sound: Sound, category: SoundCategory, position: &Vector3<f64>) {
        self.play_sound_raw(sound as u16, category, position, 1.0, 1.0);
    }

    fn broadcast_sound_in_range<P: ClientPacket>(
        &self,
        packet: &P,
        position: &Vector3<f64>,
        radius_chunks: i32,
        except: Option<Uuid>,
    ) {
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        let players = self.players.load();
        let recipients = players.iter().filter(|player| {
            if except.is_some_and(|id| player.gameprofile.id == id) {
                return false;
            }
            is_within_chebyshev_distance(
                chunk_pos,
                player.get_entity().chunk_pos.load(),
                radius_chunks,
            )
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn play_sound_event(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_event_fine(sound, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event_fine(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_sound_in_range(&packet, position, sound_event_audible_chunks(sound), None);
    }

    pub fn play_sound_event_expect(
        &self,
        player: &Player,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            1.0,
            1.0,
            seed,
        );
        self.broadcast_sound_in_range(
            &packet,
            position,
            sound_event_audible_chunks(sound),
            Some(player.gameprofile.id),
        );
    }

    pub fn play_sound_fine(
        &self,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_raw(sound as u16, category, position, volume, pitch);
    }

    /// Plays a custom sound event by identifier for all players in range.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CSoundEffect::new(
            pumpkin_protocol::IdOr::Value(pumpkin_protocol::SoundEvent {
                sound_name: sound_name.into(),
                range: None,
            }),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_sound_in_range(&packet, position, audible_chunks(volume), None);
    }

    /// Spawns a cluster of particles in the world for all players in range.
    pub fn spawn_particles(
        &self,
        particle: pumpkin_data::particle::Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        let packet = CParticle::new(
            false,
            false,
            pos,
            offset,
            max_speed,
            count as i32,
            (particle.to_id() as i32).into(),
            &[],
        );
        self.broadcast_packet_all(&packet);
    }

    /// Vanilla `ServerLevel.sendParticles` for a particle with options: `data` is the encoded
    /// options, and players farther than 32 blocks (512 with `override_limiter`) see nothing.
    #[expect(clippy::too_many_arguments)]
    pub fn send_particles_with_data(
        &self,
        particle: pumpkin_data::particle::Particle,
        data: &[u8],
        override_limiter: bool,
        always_show: bool,
        pos: Vector3<f64>,
        count: i32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        let packet = CParticle::new(
            override_limiter,
            always_show,
            pos,
            offset,
            max_speed,
            count,
            VarInt(i32::from(particle.to_id())),
            data,
        );
        let range = if override_limiter { 512.0 } else { 32.0 };
        for player in self.players.load().iter() {
            if player
                .get_entity()
                .block_pos
                .load()
                .to_centered_f64()
                .squared_distance_to_vec(&pos)
                < range * range
            {
                player.try_send_client_packet(&packet);
            }
        }
    }

    /// Encodes vanilla `TrailParticleOption` for [`Self::send_particles_with_data`].
    #[must_use]
    pub fn trail_particle_data(target: Vector3<f64>, color: i32, duration: i32) -> Vec<u8> {
        let mut data = Vec::new();
        for coordinate in [target.x, target.y, target.z] {
            data.extend_from_slice(&coordinate.to_be_bytes());
        }
        data.extend_from_slice(&color.to_be_bytes());
        // Writing to a Vec can't fail.
        pumpkin_protocol::ser::NetworkWriteExt::write_var_int(&mut data, &VarInt(duration)).ok();
        data
    }

    /// Plays a Bedrock level sound for players close enough to hear it.
    pub fn play_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
    ) {
        let packet = CLevelSoundEvent {
            sound_event: sound_id.to_string(),
            position: Vector3::new(position.x as f32, position.y as f32, position.z as f32),
            data: VarInt(extra_data),
            actor_identifier: String::new(),
            is_baby: false,
            is_global: false,
            actor_unique_id: 0,
            fire_at_position: None,
        };
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        for player in self.players.load().iter() {
            if is_within_chebyshev_distance(chunk_pos, player.get_entity().chunk_pos.load(), 1)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(data) = client.serialize_packet(&packet)
            {
                client.try_enqueue_packet(data);
            }
        }
    }

    pub fn play_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_raw_expect(player, sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_raw(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        self.broadcast_sound_in_range(&packet, position, audible_chunks(volume), None);
    }

    pub fn play_sound_raw_expect(
        &self,
        player: &Player,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        self.broadcast_sound_in_range(
            &packet,
            position,
            audible_chunks(volume),
            Some(player.gameprofile.id),
        );
    }

    /// Vanilla `Level.playSound(null, entity, ...)`: a sound that follows `entity` on clients.
    pub fn play_sound_from_entity(
        &self,
        sound: Sound,
        category: SoundCategory,
        entity: &Entity,
        volume: f32,
        pitch: f32,
    ) {
        let seed = game_random().random::<i64>();
        let packet = CEntitySoundEffect::new(
            IdOr::Id(sound as u16),
            category,
            VarInt(entity.entity_id),
            volume,
            pitch,
            seed,
        );
        self.broadcast_sound_in_range(&packet, &entity.pos.load(), audible_chunks(volume), None);
    }

    pub fn play_block_sound(&self, sound: Sound, category: SoundCategory, position: BlockPos) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound(sound, category, &new_vec);
    }

    pub fn play_block_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: BlockPos,
    ) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound_expect(player, sound, category, &new_vec);
    }

    /// Plans the islands of the entities at the start of `tickable` up to the first one whose
    /// tick can reach anywhere. Returns where that run ends and its islands, with slots relative
    /// to `tickable`, or `None` when the run ticks in list order.
    fn plan_entity_run(
        &self,
        tickable: &[(&Arc<dyn EntityBase>, Vector2<i32>)],
        players: &[Arc<Player>],
        config: &pumpkin_config::world::EntityIslandsConfig,
    ) -> (usize, Option<entity_islands::Islands>) {
        self.player_search.refresh(players);
        self.game_event_listeners
            .store(Some(Arc::new(crate::entity::mob::game_event_listeners(
                self,
            ))));
        self.contact_sections.store(Some(Arc::default()));
        // Reports past the run's end are taken again for the next run, after this one ticked,
        // so only a batch past it is taken here.
        let mut reports = Vec::with_capacity(tickable.len().min(ENTITY_REACH_SCAN));
        let mut end = tickable.len();
        while reports.len() < end {
            let from = reports.len();
            let to = (from + ENTITY_REACH_SCAN).min(tickable.len());
            reports.par_extend(
                tickable[from..to]
                    .par_iter()
                    .with_min_len(ENTITY_REACH_BATCH)
                    .map(|(entity, _)| entity_islands::EntityReach::of(entity.as_ref(), config)),
            );
            if let Some(global) = reports[from..]
                .iter()
                .position(entity_islands::EntityReach::is_global)
            {
                end = from + global;
            }
        }
        reports.truncate(end);
        let islands = (end >= entity_islands::MIN_PARALLEL_ENTITIES)
            .then(|| self.plan_islands(&tickable[..end], &reports, players, config))
            .flatten();
        self.game_event_listeners.store(None);
        self.contact_sections.store(None);
        (end, islands)
    }

    fn plan_islands(
        &self,
        run: &[(&Arc<dyn EntityBase>, Vector2<i32>)],
        reports: &[entity_islands::EntityReach],
        players: &[Arc<Player>],
        config: &pumpkin_config::world::EntityIslandsConfig,
    ) -> Option<entity_islands::Islands> {
        let block_write_checks: Vec<_> = reports
            .iter()
            .map(entity_islands::EntityReach::block_write_check)
            .collect();
        let ids: Vec<_> = run
            .iter()
            .map(|(entity, _)| entity.get_entity().entity_id)
            .collect();
        let ticking: FxHashSet<i32> = ids.iter().copied().collect();
        // Hits from other entities' turns can make these react beyond their bodies. A
        // ticking entity's stand-in links it, an idle one's stand-in replaces it.
        let mut stand_ins = Vec::new();
        for (entity, _) in run {
            if let Some(hurt) = entity
                .get_mob()
                .and_then(crate::entity::mob::Mob::hurt_reach)
            {
                let base = entity.get_entity();
                stand_ins.push((
                    !base.entity_id,
                    hurt.stand_in(
                        base.bounding_box.load(),
                        base.entity_type,
                        vec![base.entity_id],
                    ),
                ));
            }
        }
        stand_ins.extend(self.block_listener_stand_ins(run.iter().map(|(_, chunk)| *chunk)));
        // Everything else is idle for this run, including entities that ticked or were spawned
        // earlier in the tick, so they are read where they are now.
        let mut idle_entities = Vec::new();
        for entity in self.entities.load().iter() {
            let base = entity.get_entity();
            if ticking.contains(&base.entity_id) {
                continue;
            }
            let body = base.bounding_box.load();
            if let Some(hurt) = entity
                .get_mob()
                .and_then(crate::entity::mob::Mob::hurt_reach)
            {
                stand_ins.push((
                    base.entity_id,
                    hurt.stand_in(body, base.entity_type, Vec::new()),
                ));
            } else {
                idle_entities.push((base.entity_id, body, base.entity_type));
            }
        }
        let player_bodies: Vec<_> = players
            .iter()
            .map(|player| {
                let entity = player.get_entity();
                (entity.entity_id, entity.bounding_box.load())
            })
            .collect();
        let mut islands = entity_islands::plan(
            self,
            &ids,
            reports,
            &block_write_checks,
            &stand_ins,
            &idle_entities,
            &player_bodies,
            config,
        )?;
        // Start the largest islands first.
        islands
            .islands
            .sort_by_key(|island| std::cmp::Reverse(island.len()));
        Some(islands)
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick(self: &Arc<Self>, server: &Arc<Server>) {
        let start = std::time::Instant::now();

        // Light updates that finished since the last tick become visible and are sent before
        // this tick's block changes. Like vanilla's light thread, a slow update isn't waited for.
        self.level.light_engine.publish_updates(&self.level);
        self.broadcast_light_changes();
        // Vanilla `processPacketsAndTick` handles queued player packets before the level tick
        // advances time and runs scheduled ticks, so a player's action lands a tick earlier than
        // it would with the rest of `Player::tick`.
        let players = self.players.load();
        players
            .par_iter()
            .with_min_len(tick_step_min_len(players.len(), 1))
            .for_each(|player| {
                player.process_inbound_packets();
            });
        if server.tick_rate_manager.runs_normally() {
            self.purge_stale_tickets();
        }
        self.update_active_chunks();
        self.handling_tick.store(true, Relaxed);
        self.tick_environment();
        // Ticked under the lock, so a save or a loading raider never sees the raids missing.
        self.raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tick(self);

        let t_chunks = std::time::Instant::now();
        self.tick_chunks();
        let chunk_elapsed = t_chunks.elapsed();
        // Vanilla `tickChunks` ends with `broadcastChangedChunks`, so block changes from the last
        // tick's entities, commands and packets go out here, after the spawn packets the same
        // changes caused (`ChunkMap.addEntity` pairs at once).
        self.flush_block_updates();
        // Vanilla `ServerChunkCache.tick` runs `ChunkMap.tick` after ticking chunks and before
        // entities and players tick, so a change made by a packet is seen for a tick even if
        // the player's tick undoes it. It starts by re-centring every player's tracked chunks.
        for player in self.players.load().iter() {
            chunker::update_chunk_tracking(player);
        }
        self.entity_tracker.update_all(self);
        // Vanilla `runBlockEvents` ends the handling phase, so a piston powered by a scheduled
        // tick moves in that tick and its moving blocks tick with the block entities.
        self.flush_synced_block_events();
        self.handling_tick.store(false, Relaxed);

        let players = self.players.load();
        let player_count = players.len();

        let t_players = std::time::Instant::now();
        for player in players.iter() {
            player.send_hurt_velocity_before_travel();
        }
        players
            .par_iter()
            .with_min_len(tick_step_min_len(player_count, 1))
            .for_each(|player| {
                player.tick(server);
            });
        self.encoded_chunk_cache.clear();
        // Vanilla `ServerPlayer.pushEntities`: one player after another, not while frozen
        if server.tick_rate_manager.runs_normally() {
            for player in players.iter() {
                player.push_entities();
            }
        }
        for player in players.iter() {
            player.send_hurt_velocity_after_travel();
        }
        // One player after another, before entities move, like vanilla `doTick` after the
        // level tick
        for player in players.iter() {
            touch_entities(self, player);
        }
        let player_elapsed = t_players.elapsed();

        let entities_to_tick = self.entities.load();
        let entity_count = entities_to_tick.len();
        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let level_for_entities = self.level.clone();

        let t_entities = std::time::Instant::now();
        let block_chunk = |pos: Vector3<f64>| {
            Vector2::new(
                get_section_cord(pos.x.floor() as i32),
                get_section_cord(pos.z.floor() as i32),
            )
        };
        let entity_scan_batch = tick_step_min_len(entity_count, ENTITY_SCAN_BATCH);
        let entity_chunks: Vec<_> = entities_to_tick
            .par_iter()
            .with_min_len(entity_scan_batch)
            .map(|entity| block_chunk(entity.get_entity().pos.load()))
            .collect::<FxHashSet<_>>()
            .into_iter()
            .collect();
        let entity_ticking_ready: FxHashSet<_> = entity_chunks
            .par_iter()
            .with_min_len(tick_step_min_len(entity_chunks.len(), 1))
            .filter(|chunk| {
                active_chunks.ticking.contains(*chunk)
                    && level_for_entities.is_chunk_entity_ticking_ready(chunk)
            })
            .copied()
            .collect();
        // Vanilla `ServerLevel.tick` keeps entities whose chunk can entity tick in its tick list,
        // and ticks those in entity ticking range. The entity ticking promotion is a main thread
        // task queued after the chunk's ticking task, so it never comes before post-processing.
        // A passenger in the list ticks with its root vehicle (`tickPassenger`), and a player
        // always ticks.
        let (tickable, frozen): (Vec<_>, Vec<_>) = entities_to_tick
            .par_iter()
            .with_min_len(entity_scan_batch)
            .filter_map(|entity| {
                let entity_chunk = block_chunk(entity.get_entity().pos.load());
                if !entity_ticking_ready.contains(&entity_chunk) {
                    return None;
                }
                let ticks = match entity.get_entity().get_root_vehicle() {
                    Some(root) if root.get_player().is_some() => true,
                    Some(root) => {
                        let root_chunk = block_chunk(root.get_entity().pos.load());
                        entity_ticking_ready.contains(&root_chunk)
                            && active_chunks.entity_ticking.contains(&root_chunk)
                    }
                    None => active_chunks.entity_ticking.contains(&entity_chunk),
                };
                Some((entity, entity_chunk, ticks))
            })
            .partition_map(|(entity, entity_chunk, ticks)| {
                if ticks {
                    rayon::iter::Either::Left((entity, entity_chunk))
                } else {
                    rayon::iter::Either::Right(entity)
                }
            });
        // Entities outside entity ticking range stay frozen, but vanilla still checks whether
        // they despawn.
        for entity in frozen {
            if let Some(mob) = entity.get_mob() {
                gameplay::with_entity_owner(
                    entity.get_entity().entity_id,
                    || entity.rng_owner_base(),
                    || mob.get_mob_entity().check_despawn(mob),
                );
            }
        }

        let first_order = self.level.reserve_entity_tick_orders(tickable.len());
        let server_ref = server.as_ref();
        let tick_entity = |index: usize| {
            let (entity, _) = &tickable[index];
            order::set_entity_order(Some(first_order + index as u64 * order::ORDERS_PER_ENTITY));

            entity.get_entity().tick_count.fetch_add(1, Relaxed);
            gameplay::with_entity_owner(
                entity.get_entity().entity_id,
                || entity.rng_owner_base(),
                || entity.tick(entity.as_ref(), server_ref),
            );
            // Riders may tick before or after their vehicle, so both ends re-seat them.
            crate::entity::ride_tick(entity.as_ref());
            crate::entity::position_riders(entity.as_ref());
        };
        let tick_in_order = |run: std::ops::Range<usize>| {
            for index in run {
                tick_entity(index);
            }
            order::set_entity_order(None);
        };

        // Entities that can affect each other tick in list order; separate islands run in
        // parallel. An entity whose tick can reach anywhere ticks alone, between the entities
        // before it and the ones after it, which are planned once it has ticked.
        let islands_config = &server.advanced_config.world.entity_islands;
        let plan_islands = !entity_islands::plugins_observe_entity_ticks(server)
            && self
                .island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .should_plan(tickable.len());
        let t_run = std::time::Instant::now();
        if plan_islands {
            let mut largest_island = None;
            let mut start = 0;
            let mut runs = 0;
            while start < tickable.len() {
                if runs == entity_islands::MAX_PLANNED_RUNS {
                    tick_in_order(start..tickable.len());
                    break;
                }
                runs += 1;
                let (end, islands) =
                    self.plan_entity_run(&tickable[start..], &players, islands_config);
                let end = start + end;
                match islands {
                    Some(islands)
                        if entity_islands::worth_parallel(
                            islands.islands.first().map_or(0, Vec::len),
                            end - start,
                        ) =>
                    {
                        let largest = islands.islands.first().map_or(0, Vec::len);
                        largest_island = Some(largest_island.unwrap_or(0).max(largest));
                        let tick_islands = |range: std::ops::Range<usize>| {
                            for island in &islands.islands[range] {
                                for &slot in island {
                                    let index = start + slot;
                                    #[cfg(debug_assertions)]
                                    entity_islands::enter(
                                        &islands,
                                        tickable[index].0.get_entity().entity_id,
                                    );
                                    tick_entity(index);
                                }
                                order::set_entity_order(None);
                                #[cfg(debug_assertions)]
                                entity_islands::leave();
                            }
                        };
                        let mut jobs = entity_islands::island_jobs(
                            &islands.islands,
                            rayon::current_num_threads(),
                        )
                        .into_iter();
                        // All jobs are queued at once rather than split recursively, so idle
                        // threads don't wake each other one after another. This thread takes
                        // the largest.
                        let first = jobs.next();
                        rayon::scope(|scope| {
                            let tick_islands = &tick_islands;
                            for range in jobs {
                                scope.spawn(move |_| tick_islands(range));
                            }
                            if let Some(range) = first {
                                tick_islands(range);
                            }
                        });
                    }
                    _ => tick_in_order(start..end),
                }
                if end < tickable.len() {
                    tick_in_order(end..end + 1);
                }
                start = end + 1;
            }
            self.island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_plan(largest_island.unwrap_or(tickable.len()), t_run.elapsed());
        } else {
            tick_in_order(0..tickable.len());
            self.island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_serial(t_run.elapsed());
        }
        self.order_tick_spawns();
        // Vanilla `tickPassenger`: after a root vehicle ticked, `rideTick` has each vehicle's
        // `positionRider` move its passengers onto it, outermost vehicle first.
        for (entity, _) in &tickable {
            let base = entity.get_entity();
            if base.get_vehicle().is_none() && base.has_passengers() {
                self.position_passengers(entity.as_ref());
            }
        }
        let entity_elapsed = t_entities.elapsed();

        // Like vanilla `sendChanges`: this tick's pushes on players go out before the next
        // packets. Knockback gets its travel here and goes out after the next player tick.
        for player in players.iter() {
            player.send_velocity_changes();
        }

        // Vanilla `Level.tickBlockEntities` ticks one at a time in `blockEntityTickers` order.
        // Pistons landing, hoppers moving items and furnaces lighting all write blocks and
        // containers others read, so neither the order nor the ticks themselves commute.
        let t_be = std::time::Instant::now();
        let block_entity_tickers::TickPhase {
            tickers: mut block_entity_tickers,
            phase,
        } = self.block_entity_tickers.begin_phase();
        // Vanilla `LevelChunk.isTicking`: block entities tick in block ticking chunks.
        let block_ticking = &active_chunks.block_ticking;
        let mut chunk_ticking: FxHashMap<Vector2<i32>, bool> = FxHashMap::default();
        let mut last_chunk: Option<(Vector2<i32>, bool)> = None;
        let mut is_chunk_ticking = |chunk_pos: Vector2<i32>| match last_chunk {
            Some((last, ticking)) if last == chunk_pos => ticking,
            _ => {
                let ticking = *chunk_ticking.entry(chunk_pos).or_insert_with(|| {
                    block_ticking.contains(&chunk_pos)
                        && self.level.is_chunk_ticking_ready(&chunk_pos)
                });
                last_chunk = Some((chunk_pos, ticking));
                ticking
            }
        };
        // The block entities that were live in ticking chunks when the phase began.
        let mut block_entities: Vec<Arc<dyn BlockEntity>> =
            Vec::with_capacity(block_entity_tickers.len());
        block_entity_tickers.retain(|ticker| {
            let (be, live) = match ticker.visit(phase) {
                block_entity_tickers::TickerVisit::Live(be) => (be, true),
                // Vanilla skips a ticker whose block entity was removed earlier this tick.
                block_entity_tickers::TickerVisit::RemovedThisPhase(be) => (be, false),
                block_entity_tickers::TickerVisit::Removed => return false,
            };
            let position = be.get_position();
            if !is_chunk_ticking(position.chunk_position()) {
                return live;
            }
            block_entities.push(be.clone());
            // Vanilla's ticking wrapper skips a block entity whose block no longer owns
            // it. Without this, a leftover (say, a daylight detector under a `fill` of
            // air) reads the new block through its own property type and panics.
            if live && block_owns_block_entity(self.get_block(&position), be.resource_location()) {
                if let Some(loot) = be.container_loot() {
                    loot.set_world(self);
                }
                be.tick(self);
            }
            live
        });
        self.block_entity_tickers.end_phase(block_entity_tickers);
        let block_entity_count = block_entities.len();
        // Drained after all ticks, so changes (hopper -> chest) land in the same tick.
        self.flush_comparator_updates(&block_entities);
        let block_entity_elapsed = t_be.elapsed();

        self.map_chunk_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tick(&self.level);
        self.level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_change();

        if let Some(ref fight_mutex) = self.dragon_fight {
            dragon_fight::DragonFight::tick(fight_mutex, self);
        }
        for player in players.iter() {
            player.send_tick_stats();
        }

        let total_elapsed = start.elapsed();
        if total_elapsed.as_millis() > 50 {
            debug!(
                "Slow Tick [{}ms]: Chunks: {:?} | Players({}): {:?} | Entities({}): {:?} | Block Entities({}): {:?}",
                total_elapsed.as_millis(),
                chunk_elapsed,
                player_count,
                player_elapsed,
                entity_count,
                entity_elapsed,
                block_entity_count,
                block_entity_elapsed,
            );
        }
    }

    fn send_block_updated(
        &self,
        position: &BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) {
        self.register_block_change(*position, new_state);
        // Extracted collision lists are canonical VoxelShape.toAabbs() geometry.
        if old_state.to_state().collision_shapes == new_state.to_state().collision_shapes {
            return;
        }
        let ticking = {
            let active = self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.entity_ticking.contains(&position.chunk_position())
        };
        if !ticking {
            return;
        }
        let sequence = self
            .navigation_change_sequence
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        // Vanilla walks `navigatingMobs`; the index keeps the mobs in list order.
        self.entity_index.for_each_mob(&self.entities, |entity| {
            if let Some(mob) = entity.get_mob() {
                mob.get_mob_entity()
                    .on_navigation_block_changed(*position, self.uuid, sequence);
            }
        });
    }

    pub fn register_block_change(&self, position: BlockPos, block_state_id: BlockStateId) {
        self.unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(position, block_state_id);
    }

    /// Queues block state changes for broadcast to nearby players. Bulk writers like `/fill`
    /// and structure placement bypass [`set_block_state`](Self::set_block_state), so this also
    /// registers their POIs, as vanilla does for every block change.
    ///
    /// The packets go out with the next tick's [`flush_block_updates`](Self::flush_block_updates).
    pub fn queue_block_updates(&self, changes: &[(BlockPos, BlockStateId)]) {
        self.update_pois_from_stored(changes);
        let mut guard = self
            .unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, state_id) in changes {
            guard.insert(*pos, *state_id);
        }
    }

    /// The light half of vanilla `ChunkHolder.broadcastChanges`: sends the sections whose light
    /// changed to the players that see the chunk at the border of their view. Other players'
    /// clients light the chunk themselves.
    fn broadcast_light_changes(&self) {
        let changed = self.level.light_engine.take_changed_sections();
        if changed.is_empty() {
            return;
        }
        let players = self.players.load();
        for (chunk_pos, sections) in changed {
            let recipients: Vec<&Arc<Player>> = players
                .iter()
                .filter(|player| player.is_chunk_on_tracked_border(chunk_pos))
                .collect();
            if recipients.is_empty() {
                continue;
            }
            let Some(chunk) = self
                .level
                .loaded_chunks
                .get(&chunk_pos)
                .map(|chunk| chunk.value().clone())
            else {
                continue;
            };
            let light_data = match light_sections_with_data(&self.level, &chunk)
                .and_then(|light_sections| changed_light_data(&chunk, &sections, &light_sections))
            {
                Ok(light_data) => light_data,
                Err(err) => {
                    error!("Failed to write light update for chunk {chunk_pos:?}: {err}");
                    continue;
                }
            };
            Self::broadcast_java_players(
                &CLightUpdate::new(VarInt(chunk_pos.x), VarInt(chunk_pos.y), light_data),
                recipients.into_iter(),
            );
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn flush_block_updates(&self) {
        let mut block_state_updates_by_chunk_section: HashMap<
            Vector3<i32>,
            Vec<(BlockPos, BlockStateId)>,
        > = HashMap::new();
        let changes = {
            let mut guard = self
                .unsent_block_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for (position, queued_state_id) in changes {
            // Vanilla `ChunkHolder.broadcastChanges` sends the state a changed position has now,
            // so a later write without the client flag (a piston turning into `moving_piston`)
            // still reaches the client.
            let block_state_id = self
                .get_block_state_id_if_loaded(&position)
                .unwrap_or(queued_state_id);
            let chunk_section = chunk_section_from_pos(&position);
            block_state_updates_by_chunk_section
                .entry(chunk_section)
                .or_default()
                .push((position, block_state_id));
        }

        // TODO: only send packet to players who have the chunks loaded
        // TODO: Send light updates to update the wire directly next to a broken block
        for (chunk_section, updates) in block_state_updates_by_chunk_section {
            if updates.is_empty() {
                continue;
            }
            let chunk_pos = Vector2::new(chunk_section.x, chunk_section.z);
            if updates.len() == 1 {
                let (block_pos, block_state_id) = updates[0];
                let be_block_id = BlockState::to_be_network_id(block_state_id);
                self.broadcast_to_chunk_editioned(
                    chunk_pos,
                    &CBlockUpdate::new(block_pos, i32::from(block_state_id.as_u16()).into()),
                    &pumpkin_protocol::bedrock::client::CUpdateBlock::new(block_pos, be_block_id),
                );
                if let Some(block_entity) = self.get_block_entity(&block_pos)
                    && let Some(nbt) = block_entity.update_packet_nbt(block_state_id)
                {
                    let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                    self.broadcast_to_chunk(
                        chunk_pos,
                        &CBlockEntityData::new(
                            block_pos,
                            VarInt(block_entity.get_id() as i32),
                            bytes.as_ref().into(),
                        ),
                    );
                }
                if let Some(data) = self.bedrock_block_entity_data(block_state_id, block_pos) {
                    self.broadcast_to_chunk_bedrock(
                        chunk_pos,
                        &CBlockActorData::new(block_pos, data),
                    );
                }
            } else {
                let players = self.players.load();
                let mut java_recipients = Vec::new();

                let recipients = players.iter().filter(|p| {
                    p.watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                });

                let mut bedrock_packets = Vec::new();
                for (block_pos, block_state_id) in &updates {
                    let be_block_id = BlockState::to_be_network_id(*block_state_id);
                    let update_packet = pumpkin_protocol::bedrock::client::CUpdateBlock::new(
                        *block_pos,
                        be_block_id,
                    );
                    let actor_packet = self
                        .bedrock_block_entity_data(*block_state_id, *block_pos)
                        .map(|data| CBlockActorData::new(*block_pos, data));
                    bedrock_packets.push((update_packet, actor_packet));
                }

                let mut bedrock_recipients = Vec::new();
                for p in recipients {
                    match p.client.as_ref() {
                        ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                        ClientPlatform::Bedrock(be_client) => {
                            bedrock_recipients.push(be_client);
                        }
                    }
                }

                for be_client in bedrock_recipients {
                    for (update_packet, actor_packet) in &bedrock_packets {
                        if let Ok(data) = be_client.serialize_packet(update_packet) {
                            be_client.try_enqueue_packet(data);
                        }
                        if let Some(actor_packet) = actor_packet
                            && let Ok(data) = be_client.serialize_packet(actor_packet)
                        {
                            be_client.try_enqueue_packet(data);
                        }
                    }
                }

                Self::broadcast_java_clients(
                    &CMultiBlockUpdate::new(&updates),
                    java_recipients.into_iter(),
                );

                for (block_pos, block_state_id) in &updates {
                    if let Some(block_entity) = self.get_block_entity(block_pos)
                        && let Some(nbt) = block_entity.update_packet_nbt(*block_state_id)
                    {
                        let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                        self.broadcast_to_chunk(
                            chunk_pos,
                            &CBlockEntityData::new(
                                *block_pos,
                                VarInt(block_entity.get_id() as i32),
                                bytes.as_ref().into(),
                            ),
                        );
                    }
                }
            }

            let mut bedrock_water_packets = Vec::new();
            for (block_pos, block_state_id) in &updates {
                let water_state = bedrock_water_state(*block_state_id);
                let packet = pumpkin_protocol::bedrock::client::CUpdateBlock::with_layer(
                    *block_pos,
                    BlockState::to_be_network_id(water_state),
                    1,
                );
                bedrock_water_packets.push(packet);
            }

            if !bedrock_water_packets.is_empty() {
                let players = self.players.load();
                let recipients = players.iter().filter(|player| {
                    player
                        .watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                });
                for player in recipients {
                    if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                        for packet in &bedrock_water_packets {
                            if let Ok(data) = client.serialize_packet(packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn tick_environment(self: &Arc<Self>) {
        let (is_night, time_of_day) = {
            let mut level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Vanilla `ServerLevel.tickTime`. Periodic `CUpdateTime` is
            // `forceGameTimeSynchronization` in `Server::tick_worlds`, *before*
            // this increment. The clocks already ticked in `Server::tick_clocks`.
            level_time.tick_game_time();
            self.game_time.store(level_time.world_age, Relaxed);

            // Auto-save logic
            if level_time.world_age % 100 == 0 {
                self.level.should_unload.store(true, Relaxed);
                let cleaned_chunks = self.clean_memory();
                if !cleaned_chunks.is_empty() {
                    let world_clone = self.clone();
                    if let Some(server) = self.server.upgrade() {
                        server.spawn_task(async move {
                            world_clone.remove_entities_in_chunks(&cleaned_chunks).await;
                            world_clone.level.clean_entity_chunks(&cleaned_chunks);
                        });
                    }
                }
                // If autosave is configured and this tick will trigger an autosave, don't double notify
                if self.level.autosave_ticks == 0 {
                    self.level.level_channel.notify();
                } else {
                    let autosave = self.level.autosave_ticks as i64;
                    if autosave == 0 || level_time.world_age % autosave != 0 {
                        self.level.level_channel.notify();
                    }
                }
            }
            if self.level.autosave_ticks > 0 && self.level.save_enabled.load(Relaxed) {
                let autosave = self.level.autosave_ticks as i64;
                if autosave > 0 && level_time.world_age % autosave == 0 {
                    self.level.should_save.store(true, Relaxed);
                    self.level.level_channel.notify();
                }
            }
            (level_time.is_night(), level_time.time_of_day)
        };

        let raining = {
            let mut weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            weather.tick_weather(self);
            weather.is_raining()
        };

        if self.should_skip_night() && is_night {
            let time = time_of_day + 24000;
            self.level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_time(time - time % 24000);
            self.clock_changed();

            // Vanilla `wakeUpAllPlayers`.
            self.sleep_status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove_all_sleepers();
            for player in self.players.load().iter() {
                if player.sleeping_since.load().is_some() {
                    player.wake_up();
                }
            }

            if raining && self.level_info.load().game_rules.advance_weather {
                self.weather
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reset_weather_cycle();
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick_chunks(self: &Arc<Self>) {
        let random_tick_speed = self.level_info.load().game_rules.random_tick_speed;

        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let tick_data = self.level.get_tick_data(
            &active_chunks.entity_ticking,
            &active_chunks.ticking,
            random_tick_speed,
        );

        // Vanilla `LevelTicks.runCollectedTicks`: scheduled ticks run one at a time in their sorted
        // order, block ticks before fluid ticks, and only if the block or fluid is still the one
        // the tick was scheduled for. Redstone timing depends on that order.
        for scheduled_tick in &tick_data.block_ticks {
            let pos = scheduled_tick.position;
            let block = self.get_block(&pos);
            if block.id != scheduled_tick.value.id {
                continue;
            }
            if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
                gameplay::with_owner(
                    || format!("block@{},{},{}", pos.0.x, pos.0.y, pos.0.z),
                    || {
                        pumpkin_block.on_scheduled_tick(OnScheduledTickArgs {
                            world: self,
                            block,
                            position: &pos,
                        });
                    },
                );
            }
        }

        for scheduled_tick in &tick_data.fluid_ticks {
            let pos = scheduled_tick.position;
            // Vanilla `ServerLevel.tickFluid` runs the tick only if the fluid is still exactly
            // the scheduled type, so a source tick doesn't run on flowing fluid and vice versa.
            let state_id = self.get_block_state_id(&pos);
            if Self::get_fluid_type_from_state_id(state_id).id != scheduled_tick.value.id {
                continue;
            }
            // Pumpkin keys fluid behaviour by the flowing variant.
            let fluid = Self::get_fluid_from_state_id(state_id);
            if let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id) {
                gameplay::with_owner(
                    || format!("fluid@{},{},{}", pos.0.x, pos.0.y, pos.0.z),
                    || pumpkin_fluid.on_scheduled_tick(self, fluid, &pos),
                );
            }
        }

        // Vanilla `ServerChunkCache.tickChunks` counts the mobs after scheduled ticks and raids
        // ran. Until the next count only natural spawns change it (`SpawnState.afterSpawn`).
        self.spawn_state.store(Arc::new(SpawnState::new(
            active_chunks.spawn_candidates.len() as i32,
            &self.entities,
            self,
        )));

        // Vanilla `ServerChunkCache.tickChunks` spawns in every spawning chunk before it ticks
        // the block ticking chunks (precipitation, then random ticks).
        let spawn_state = self.spawn_state.load();
        let (spawn_mobs, peaceful) = {
            let lock = self.level_info.load();
            (
                lock.game_rules.spawn_mobs,
                lock.difficulty == Difficulty::Peaceful,
            )
        };
        // Vanilla spawns no category at all while `spawn_mobs` is off.
        let spawn_enemies = spawn_mobs && !peaceful && self.spawn_enemies.load(Relaxed);
        // Vanilla `spawnPersistent` follows game time, so `/time set` and a stopped daylight
        // cycle don't shift or stop the 400-tick schedule.
        let spawn_passives = self.get_world_age() % 400 == 0;
        let spawn_passives = spawn_passives && spawn_mobs;

        let spawn_list = Arc::new(natural_spawner::get_filtered_spawning_categories(
            &spawn_state,
            spawn_mobs,
            spawn_enemies,
            spawn_passives,
        ));

        // Vanilla `ChunkMap.collectSpawningChunks` takes
        // the spawn candidates that tick and have a player within 128 blocks, and ticks them even
        // when no category can spawn, for thunder and inhabited time.
        let candidates: Vec<_> = active_chunks.spawn_candidates.iter().collect();
        let mut spawning_chunks: Vec<_> = candidates
            .par_iter()
            .with_min_len(chunk_step_min_len(candidates.len(), 1))
            .filter(|pos| {
                active_chunks.ticking.contains(**pos)
                    && spawn_state.any_player_close_enough_for_spawning(***pos)
                    && self.level.is_chunk_ticking_ready(pos)
            })
            .filter_map(|pos| {
                self.level
                    .read_chunk_sync(pos, std::clone::Clone::clone)
                    .map(|chunk| (**pos, chunk))
            })
            .collect();

        game_random().shuffle(&mut spawning_chunks);

        // Nothing in the chunk loop changes the weather, so it is read once.
        let weather = (self.is_raining(), self.is_thundering());
        let decided: Vec<_> = spawning_chunks
            .par_iter()
            .with_min_len(chunk_step_min_len(spawning_chunks.len(), 8))
            .map(|(pos, chunk)| {
                chunk.inhabited_time.fetch_add(1, Relaxed);
                let entity_ticking = active_chunks.entity_ticking.contains(pos);
                let spawns = gameplay::with_owner(
                    || format!("chunk@{},{}", pos.x, pos.y),
                    || {
                        self.tick_spawning_chunk(
                            *pos,
                            chunk,
                            entity_ticking,
                            weather,
                            &spawn_list,
                            &spawn_state,
                        )
                    },
                );
                (*pos, spawns)
            })
            .collect();
        // Vanilla ticks the spawning chunks one after another, so each sees the mobs the
        // chunks before it spawned against the local mob cap.
        for (pos, spawns) in decided {
            gameplay::with_owner(
                || format!("chunk@{},{}", pos.x, pos.y),
                || spawn_state.commit(self, pos, spawns),
            );
        }

        for pos in tick_data.precipitation {
            gameplay::with_owner(
                || {
                    let chunk = pos.chunk_position();
                    format!("chunk@{},{}", chunk.x, chunk.y)
                },
                || self.tick_precipitation(pos),
            );
        }

        // Parallel random ticks. Chunks tick in parallel, but each chunk's samples
        // run in order on one thread, like vanilla's `ServerLevel.tickChunk`.
        let world = self.clone();
        let chunk_samples: Vec<_> = tick_data
            .random_ticks
            .chunk_by(|a, b| a.position.chunk_position() == b.position.chunk_position())
            .collect();
        chunk_samples
            .par_iter()
            .with_min_len(chunk_step_min_len(chunk_samples.len(), 1))
            .for_each(|samples| {
                let world = world.clone();
                let _owner = gameplay::is_locked_down().then(|| {
                    let chunk = samples[0].position.chunk_position();
                    gameplay::OwnerScope::enter(format!("chunk@{},{}", chunk.x, chunk.y))
                });
                for scheduled_tick in *samples {
                    let pos = scheduled_tick.position;
                    let (block, fluid) =
                        match (scheduled_tick.tick_block, scheduled_tick.tick_fluid) {
                            (true, true) => {
                                let (b, f) = world.get_block_and_fluid(&pos);
                                (Some(b), Some(f))
                            }
                            (true, false) => (Some(world.get_block(&pos)), None),
                            (false, true) => (None, Some(world.get_fluid(&pos))),
                            (false, false) => (None, None),
                        };

                    let pos_key = || format!("{},{},{}", pos.0.x, pos.0.y, pos.0.z);
                    if let Some(block) = block {
                        gameplay::log_event("randomTick", pos_key, || block.name.to_owned());
                        if let Some(pumpkin_block) =
                            world.block_registry.get_pumpkin_block(block.id)
                        {
                            pumpkin_block.random_tick(RandomTickArgs {
                                world: &world,
                                block,
                                position: &pos,
                            });
                        }
                    }

                    if let Some(fluid) = fluid {
                        gameplay::log_event("fluidRandomTick", pos_key, || {
                            fluid.name.trim_start_matches("flowing_").to_owned()
                        });
                        if let Some(pumpkin_fluid) =
                            world.block_registry.get_pumpkin_fluid(fluid.id)
                        {
                            pumpkin_fluid.random_tick(fluid, &world, &pos);
                        }
                    }
                }
            });

        // Vanilla `ServerChunkCache.tickChunks` ticks custom spawners after the chunks.
        if spawn_mobs && self.dimension == Dimension::OVERWORLD {
            self.phantom_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tick(self, spawn_enemies);
            self.patrol_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tick(self, spawn_enemies);
            self.cat_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tick(self);
            self.village_siege
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tick(self, spawn_enemies);
            self.wandering_trader_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tick(self);
        }
    }

    pub fn contains_any_liquid(&self, bounding_box: BoundingBox) -> bool {
        crate::entity::r#type::CreatureSpawnLevel::contains_any_liquid(self, bounding_box)
    }

    // FlowingFluid.getFlow()
    pub fn get_fluid_velocity(
        &self,
        pos0: BlockPos,
        fluid0: &Fluid,
        state0: &FluidState,
    ) -> Vector3<f64> {
        let mut velo = Vector3::default();

        for dir in BlockDirection::horizontal() {
            let offset = dir.to_offset();
            let pos = pos0.offset(offset);

            let (neighbor_fluid, neighbor_state) = self.get_fluid_and_fluid_state(&pos);

            if neighbor_fluid.matches_type(fluid0) {
                let mut neighbor_height = neighbor_state.height;
                let mut amplitude = 0.0;

                if neighbor_height == 0.0 {
                    let state_id = self.get_block_state_id(&pos);
                    let block_id = state_id.to_block_id();
                    let block_state = state_id.to_state();

                    let blocks_movement = blocks_movement(block_state, block_id);

                    if !blocks_movement {
                        let down_pos = pos.down();
                        let (down_fluid, down_state) = self.get_fluid_and_fluid_state(&down_pos);

                        if down_fluid.matches_type(fluid0) {
                            neighbor_height = down_state.height;
                            if neighbor_height > 0.0 {
                                amplitude = f64::from(state0.height)
                                    - (f64::from(neighbor_height) - 0.888_888_9);
                            }
                        }
                    }
                } else if neighbor_height > 0.0 {
                    amplitude = f64::from(state0.height) - f64::from(neighbor_height);
                }

                if amplitude != 0.0 {
                    velo.x += f64::from(offset.x) * amplitude;
                    velo.z += f64::from(offset.z) * amplitude;
                }
            }
        }

        if state0.falling {
            for dir in BlockDirection::horizontal() {
                let pos = pos0.offset(dir.to_offset());

                if self.is_solid_face(fluid0.id, pos, dir.to_block_direction())
                    || self.is_solid_face(fluid0.id, pos.up(), dir.to_block_direction())
                {
                    if velo.length_squared() != 0.0 {
                        velo = velo.normalize();
                    }

                    velo.y -= 6.0;
                    break;
                }
            }
        }

        if velo.length_squared() == 0.0 {
            velo
        } else {
            velo.normalize()
        }
    }

    // FlowingFluid.isSolidFace()
    fn is_solid_face(&self, fluid0_id: u16, pos: BlockPos, direction: BlockDirection) -> bool {
        let id = self.get_block_state_id(&pos);

        let fluid = Fluid::from_state_id(id).unwrap_or(&Fluid::EMPTY);

        if Fluid::same_fluid_type(fluid.id, fluid0_id) {
            return false;
        }

        if direction == BlockDirection::Up {
            return true;
        }

        let block = Block::from_state_id(id);
        let state = BlockState::from_id(id);

        // Doesn't count blue ice or packed ice

        if block == &Block::ICE || block == &Block::FROSTED_ICE {
            return false;
        }

        state.is_side_solid(direction)
    }

    pub fn check_outline<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_outline_shape: bool,
        mut using_outline_shape: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.outline_shapes.is_empty() {
            // Apparently we need this for air and moving pistons

            return true;
        }

        let mut inside = false;
        'shapes: for shape in state.get_block_outline_shapes_at(&pos) {
            let outline_shape = shape.at_pos(pos);

            if outline_shape.intersects(bounding_box) {
                inside = true;

                if !use_outline_shape {
                    break 'shapes;
                }

                using_outline_shape(&outline_shape);
            }
        }

        inside
    }

    pub fn check_collision<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_collision_shape: bool,
        mut on_collision: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.is_air() || !state.is_solid() {
            return false;
        }

        let mut shapes = state
            .get_block_collision_shapes_at(&pos)
            .map(|shape| shape.at_pos(pos));

        if use_collision_shape {
            let mut collided = false;
            for collision_shape in shapes {
                if collision_shape.intersects(bounding_box) {
                    collided = true;
                    // Convert to BB and trigger the callback
                    on_collision(&collision_shape);
                }
            }
            collided
        } else {
            shapes.any(|s| s.intersects(bounding_box))
        }
    }

    /// Block-local collision shapes of `state` for `entity`, like vanilla
    /// `getCollisionShape(level, pos, CollisionContext.of(entity))`.
    pub fn entity_collision_shapes<'a>(
        entity: &dyn EntityBase,
        state: &'a BlockState,
        pos: &BlockPos,
    ) -> impl Iterator<Item = BoundingBox> + use<'a> {
        let block = Block::from_state_id(state.id);
        let powder_snow = (block == &Block::POWDER_SNOW)
            .then(|| crate::block::blocks::powder_snow::collision_shape_for_entity(entity, pos))
            .flatten();
        let scaffolding = (block == &Block::SCAFFOLDING).then(|| {
            crate::block::blocks::scaffolding::collision_shapes_for_entity(entity, state, pos)
        });
        let lava = (block == &Block::LAVA)
            .then(|| {
                crate::entity::passive::strider::lava_collision_shape_for_entity(entity, state, pos)
            })
            .flatten();
        let plain =
            (block != &Block::POWDER_SNOW && block != &Block::SCAFFOLDING && block != &Block::LAVA)
                .then(|| state.get_block_collision_shapes_at(pos));
        powder_snow
            .into_iter()
            .chain(scaffolding.into_iter().flatten())
            .chain(lava)
            .chain(plain.into_iter().flatten())
    }

    /// Vanilla `EntityCollisionContext.isAbove`: the entity's feet are above a shape at `pos`
    /// whose top is `shape_max_y`.
    pub(crate) fn is_entity_above(
        entity: &crate::entity::Entity,
        pos: &BlockPos,
        shape_max_y: f64,
    ) -> bool {
        // The tolerance is a Java float.
        entity.pos.load().y > f64::from(pos.0.y) + shape_max_y - f64::from(1.0E-5f32)
    }

    // For adjusting movement
    pub fn get_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> (Vec<BoundingBox>, Vec<(usize, BlockPos)>) {
        let mut collisions = Vec::new();

        let mut positions = Vec::new();

        let min = BlockPos::floored_v(bounding_box.min.add_raw(0.0, -0.50001, 0.0));
        let max = bounding_box.max_block_pos();
        let states = BlockPos::iterate(min, max).zip(self.get_block_state_ids_in(min, max));

        let mut push_shapes = |pos: BlockPos, shapes: &mut dyn Iterator<Item = BoundingBox>| {
            let mut collided = false;
            for shape in shapes {
                let shape = shape.at_pos(pos);
                if shape.intersects(&bounding_box) {
                    collided = true;
                    collisions.push(shape);
                }
            }
            if collided {
                positions.push((collisions.len(), pos));
            }
        };

        for (pos, id) in states {
            let state = BlockState::from_id(id);

            if state.is_air() {
                continue;
            }

            let piston_shapes = if Block::from_state_id(state.id) == &Block::MOVING_PISTON {
                self.moving_piston_collision_shapes(&pos)
            } else {
                Vec::new()
            };
            push_shapes(
                pos,
                &mut Self::entity_collision_shapes(entity, state, &pos).chain(piston_shapes),
            );
        }

        // Vanilla `BlockCollisions` also reads the blocks around the box, keeping moving pistons
        // on its faces and edges, since a moving block's shape reaches into the next block.
        if crate::block::entities::piston::any_moving_blocks() {
            let outer_min =
                BlockPos::floored_v(bounding_box.min.add_raw(-1.0E-7, -1.0E-7, -1.0E-7))
                    .offset(Vector3::new(-1, -1, -1));
            let outer_max = BlockPos::floored_v(bounding_box.max.add_raw(1.0E-7, 1.0E-7, 1.0E-7))
                .offset(Vector3::new(1, 1, 1));
            for pos in BlockPos::iterate(outer_min, outer_max) {
                let p = pos.0;
                if (min.0.x..=max.0.x).contains(&p.x)
                    && (min.0.y..=max.0.y).contains(&p.y)
                    && (min.0.z..=max.0.z).contains(&p.z)
                {
                    continue;
                }
                let edges = usize::from(p.x == outer_min.0.x || p.x == outer_max.0.x)
                    + usize::from(p.y == outer_min.0.y || p.y == outer_max.0.y)
                    + usize::from(p.z == outer_min.0.z || p.z == outer_max.0.z);
                if edges == 3 || self.get_block(&pos) != &Block::MOVING_PISTON {
                    continue;
                }
                push_shapes(
                    pos,
                    &mut self.moving_piston_collision_shapes(&pos).into_iter(),
                );
            }
        }

        (collisions, positions)
    }

    /// Vanilla `MovingPistonBlock.getCollisionShape`: the moving block's shapes, from its block
    /// entity.
    fn moving_piston_collision_shapes(&self, pos: &BlockPos) -> Vec<BoundingBox> {
        self.get_block_entity(pos)
            .and_then(|block_entity| {
                block_entity
                    .as_any()
                    .downcast_ref::<crate::block::entities::piston::PistonBlockEntity>()
                    .map(crate::block::entities::piston::PistonBlockEntity::collision_shapes)
            })
            .unwrap_or_default()
    }

    /// Vanilla `findFreePosition`: the point in `allowed_centers` closest to `preferred_center`
    /// where a box of `size` touches no block inside the world border.
    pub fn find_free_position(
        &self,
        source: &dyn EntityBase,
        allowed_centers: &BoundingBox,
        preferred_center: Vector3<f64>,
        size: Vector3<f64>,
    ) -> Option<Vector3<f64>> {
        let (collisions, _) =
            self.get_block_collisions(allowed_centers.expand(size.x, size.y, size.z), source);
        let mut free_spots = vec![*allowed_centers];
        {
            let border = self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for shape in collisions {
                if !border.contains(shape.min.x, shape.min.z)
                    || !border.contains(shape.max.x - 1.0E-5, shape.max.z - 1.0E-5)
                {
                    continue;
                }
                let blocked = shape.expand(size.x / 2.0, size.y / 2.0, size.z / 2.0);
                free_spots = free_spots
                    .iter()
                    .flat_map(|spot| spot.subtract(&blocked))
                    .collect();
            }
        }
        free_spots
            .iter()
            .map(|spot| spot.closest_point_to(preferred_center))
            .min_by(|a, b| {
                (*a - preferred_center)
                    .length_squared()
                    .total_cmp(&(*b - preferred_center).length_squared())
            })
    }

    pub fn is_space_empty(&self, bounding_box: BoundingBox) -> bool {
        let min = bounding_box.min_block_pos();
        let max = bounding_box.max_block_pos();

        for pos in BlockPos::iterate(min, max) {
            let state = self.get_block_state(&pos);
            let collided = Self::check_collision(&bounding_box, pos, state, false, |_| ());

            if collided {
                return false;
            }
        }
        true
    }

    /// Vanilla's `BlockView.getDismountHeight()`.
    /// Returns the Y surface height for dismounting at the given block position,
    /// or `f64::NEG_INFINITY` if no valid surface exists.
    pub fn get_dismount_height(&self, pos: &BlockPos) -> f64 {
        let state = self.get_block_state(pos);
        let max_y = state
            .get_block_collision_shapes_at(pos)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if max_y != f64::NEG_INFINITY {
            return max_y;
        }
        // No collision at pos — check block below
        let below = BlockPos(Vector3::new(pos.0.x, pos.0.y - 1, pos.0.z));
        let below_state = self.get_block_state(&below);
        let below_max_y = below_state
            .get_block_collision_shapes_at(&below)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if below_max_y >= 1.0 {
            below_max_y - 1.0
        } else {
            f64::NEG_INFINITY
        }
    }

    pub fn tick_spawning_chunk(
        self: &Arc<Self>,
        chunk_pos: Vector2<i32>,
        chunk: &Arc<ChunkData>,
        entity_ticking: bool,
        (is_raining, is_thundering): (bool, bool),
        spawn_list: &Vec<&'static MobCategory>,
        spawn_state: &Arc<SpawnState>,
    ) -> ChunkSpawns {
        // Vanilla `tickThunder`, only in entity ticking chunks.
        if entity_ticking
            && is_raining
            && is_thundering
            && game_random().random_range(0..100_000) == 0
        {
            self.tick_thunder(chunk_pos);
        }

        // Vanilla checks `canSpawnEntitiesInChunk` before the local mob caps. Neither check has
        // side effects, so the cheaper cap check runs first and spares the chunk lookups.
        let categories: Vec<_> = spawn_list
            .iter()
            .copied()
            .filter(|category| spawn_state.can_spawn_for_category_local(category, chunk_pos))
            .collect();
        if categories.is_empty() || !self.can_spawn_entities_in_chunk(chunk_pos) {
            return ChunkSpawns::default();
        }
        spawn_for_chunk(
            self,
            chunk_pos,
            chunk,
            spawn_state,
            &categories,
            is_thundering,
        )
    }

    /// Vanilla `ServerLevel.canSpawnEntitiesInChunk`: the chunk's entities can tick and the chunk
    /// is inside the world border.
    pub fn can_spawn_entities_in_chunk(&self, chunk_pos: Vector2<i32>) -> bool {
        if !self.level.is_chunk_entity_ticking_ready(&chunk_pos) {
            return false;
        }
        let border = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (min_x, min_z) = (f64::from(chunk_pos.x << 4), f64::from(chunk_pos.y << 4));
        border.contains(min_x, min_z) && border.contains(min_x + 15.0, min_z + 15.0)
    }

    fn tick_thunder(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let random_pos = self
            .level
            .get_block_random_pos(chunk_pos.x << 4, 0, chunk_pos.y << 4, 15);
        let pos = self.find_lightning_target_around(random_pos);
        if !self.is_raining_at(&pos) {
            return;
        }
        let difficulty = crate::entity::mob::equipment::RegionalDifficulty::at(self, pos.to_f64());
        let is_trap = self.level_info.load().game_rules.spawn_mobs
            && game_random().random::<f64>() < f64::from(difficulty.effective_difficulty) * 0.01
            && !pumpkin_data::tag::Taggable::has_tag(
                self.get_block(&pos.down()),
                &pumpkin_data::tag::Block::MINECRAFT_LIGHTNING_RODS,
            );
        if is_trap {
            let horse = crate::entity::r#type::from_type(
                &EntityType::SKELETON_HORSE,
                Vector3::new(f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z)),
                self,
                uuid::Uuid::new_v4(),
            );
            if let Some(skeleton_horse) =
                horse
                    .cast_any()
                    .downcast_ref::<crate::entity::passive::skeleton_horse::SkeletonHorseEntity>()
            {
                skeleton_horse.set_trap(true);
                crate::entity::ageable::AgeableMob::set_age(skeleton_horse, 0);
            }
            self.spawn_entity(horse);
        }
        let bolt = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos.to_f64().add_raw(0.5, 0.0, 0.5),
            self,
            uuid::Uuid::new_v4(),
        );
        if let Some(lightning) = bolt
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            lightning.set_visual_only(is_trap);
        }
        self.spawn_entity(bolt);
    }

    fn find_lightning_target_around(&self, pos: BlockPos) -> BlockPos {
        let mut center = BlockPos(Vector3::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        ));
        if let Some(rod) = self.find_lightning_rod(center) {
            return rod;
        }
        let max_y = self.dimension.min_y + self.dimension.height - 1;
        let search = BoundingBox::new(
            Vector3::new(
                f64::from(center.0.x),
                f64::from(center.0.y),
                f64::from(center.0.z),
            ),
            Vector3::new(
                f64::from(center.0.x + 1),
                f64::from(max_y + 2),
                f64::from(center.0.z + 1),
            ),
        )
        .expand(3.0, 3.0, 3.0);
        let mut targets: Vec<BlockPos> = self
            .get_entities_at_box(&search)
            .iter()
            .filter_map(|entity| entity.get_living_entity().map(|_| entity.get_entity()))
            .chain(
                self.get_players_at_box(&search)
                    .iter()
                    .map(|player| &player.living_entity.entity),
            )
            .filter(|entity| entity.is_alive() && self.can_see_sky(&entity.block_pos.load()))
            .map(|entity| entity.block_pos.load())
            .collect();
        if !targets.is_empty() {
            return targets.swap_remove(game_random().random_range(0..targets.len()));
        }
        if center.0.y == self.dimension.min_y - 1 {
            center = center.up_height(2);
        }
        center
    }

    pub fn sections_to_village(&self, section: SectionPos) -> i32 {
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sections_to_village(section)
    }

    pub fn is_close_to_village(&self, pos: &BlockPos, section_distance: i32) -> bool {
        section_distance <= PoiStorage::MAX_VILLAGE_DISTANCE
            && self.sections_to_village(SectionPos::of(pos)) <= section_distance
    }

    pub fn is_village(&self, pos: &BlockPos) -> bool {
        self.is_close_to_village(pos, 1)
    }

    fn find_lightning_rod(&self, center: BlockPos) -> Option<BlockPos> {
        let (rod, _) = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_closest_where(center, LIGHTNING_ROD_SEARCH_RADIUS, |poi_type, rod_pos| {
                PoiType::from_name(poi_type) == Some(PoiType::LightningRod)
                    && rod_pos.0.y
                        == self.get_heightmap_height(WorldSurface, rod_pos.0.x, rod_pos.0.z)
            })?;
        Some(rod.up())
    }

    pub fn get_world_age(&self) -> i64 {
        self.game_time.load(Relaxed)
    }

    #[cfg(test)]
    pub fn set_world_age(&self, world_age: i64) {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age = world_age;
        self.game_time.store(world_age, Relaxed);
    }

    /// Vanilla `MinecraftServer.forceGameTimeSynchronization`.
    ///
    /// Broadcasts current overworld `getGameTime()` with an empty clock map.
    /// Must run before [`crate::world::time::LevelTime::tick_game_time`]: the client
    /// already advanced to this number in `ClientLevel.tickTime()`. Sending the
    /// post-increment value, or a clock snapshot, makes `getGameTime()` hold
    /// for two client ticks, so `Entity.limitPistonMovement` does not reset
    /// `pistonDeltas` and clips the second honey/piston step at ±0.51.
    pub fn force_game_time_synchronization(&self, server: &Server) {
        let level_time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        level_time.send_game_time_sync(server);
    }

    pub fn get_time_of_day(&self) -> i64 {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day
    }

    pub fn set_time_of_day(&self, time: i64) {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_time(time);
        self.clock_changed();
    }

    /// Vanilla `ServerClockManager.modifyClock`: after the clock this world keeps changed, the
    /// worlds that show it take it over and all their players are sent it.
    pub fn clock_changed(&self) {
        let state = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(server) = self.server.upgrade() else {
            state.send_time(self);
            return;
        };
        for world in server.worlds.load().iter() {
            let shows_this_clock = server
                .clock_world(world)
                .is_some_and(|owner| std::ptr::eq(owner.as_ref(), self));
            if !shows_this_clock {
                continue;
            }
            let level_time = {
                let mut guard = world
                    .level_time
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.copy_clock_from(&state);
                guard.clone()
            };
            level_time.send_time(world);
        }
    }

    /// Vanilla `Level.isRaining`.
    pub fn is_raining(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_raining()
    }

    pub fn is_raining_at(&self, pos: &BlockPos) -> bool {
        if !self.is_raining() {
            return false;
        }
        if self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y {
            return false;
        }
        self.can_see_sky(pos)
            && self
                .get_biome(pos)
                .weather
                .is_rain_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
    }

    /// Vanilla `Level.precipitationAt`.
    pub fn precipitation_at(&self, pos: &BlockPos) -> Precipitation {
        if !self.is_raining()
            || !self.can_see_sky(pos)
            || self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y
        {
            return Precipitation::None;
        }
        self.get_biome(pos)
            .weather
            .precipitation_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
    }

    /// Vanilla `ServerLevel.tickPrecipitation`: freezes water and piles up snow at the top of the
    /// column at `pos`.
    pub fn tick_precipitation(self: &Arc<Self>, pos: BlockPos) {
        let top = BlockPos::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        );
        let below = top.down();
        let weather = &self.get_biome(&top).weather;
        if self.should_freeze(weather, &below) && self.allow_block_form(below, &Block::ICE) {
            self.set_block_state(&below, Block::ICE.default_state.id, BlockFlags::NOTIFY_ALL);
        }

        if self.is_raining() {
            let max_height = self
                .level_info
                .load()
                .game_rules
                .max_snow_accumulation_height;
            if max_height > 0 && self.should_snow(weather, &top) {
                let (block, state_id) = self.get_block_and_state_id(&top);
                let next_state = if block == &Block::SNOW {
                    let mut props = SnowLikeProperties::from_state_id(state_id);
                    (i64::from(props.layers) < max_height.min(8)).then(|| {
                        props.layers += 1;
                        props.to_state_id(&Block::SNOW)
                    })
                } else {
                    Some(Block::SNOW.default_state.id)
                };
                // TODO: vanilla pushes entities up out of a grown layer (`Block.pushEntitiesUp`).
                if let Some(next_state) = next_state
                    && self.allow_block_form(top, &Block::SNOW)
                {
                    self.set_block_state(&top, next_state, BlockFlags::NOTIFY_ALL);
                }
            }

            let precipitation =
                weather.precipitation_at(below.0.x, below.0.y, below.0.z, self.sea_level);
            if precipitation != Precipitation::None {
                let (block, state_id) = self.get_block_and_state_id(&below);
                if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
                    pumpkin_block.handle_precipitation(HandlePrecipitationArgs {
                        world: self,
                        block,
                        state_id,
                        position: &below,
                        precipitation,
                    });
                }
            }
        }
    }

    /// Fires the plugin `BlockFormEvent` for weather forming `block` at `pos`; `false` if a plugin
    /// cancelled it.
    fn allow_block_form(&self, pos: BlockPos, block: &'static Block) -> bool {
        self.server.upgrade().is_none_or(|server| {
            let mut event =
                crate::plugin::api::events::block::block_form::BlockFormEvent::new(pos, block);
            server.plugin_manager.fire_blocking(&server, &mut event);
            !event.cancelled
        })
    }

    /// Vanilla `Biome.shouldFreeze` with the neighbour check: a still water source in the cold
    /// with at least one side not water.
    fn should_freeze(&self, weather: &BiomeWeather, pos: &BlockPos) -> bool {
        if weather.warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
            || !self.is_within_build_height(pos)
            || self.get_block_light_level(pos).unwrap_or(0) >= 10
        {
            return false;
        }
        let (block, state_id) = self.get_block_and_state_id(pos);
        if block != &Block::WATER || WaterLikeProperties::from_state_id(state_id).level != 0 {
            return false;
        }
        let is_water = |pos: BlockPos| self.get_fluid(&pos).has_tag(&tag::Fluid::MINECRAFT_WATER);
        !(is_water(pos.west())
            && is_water(pos.east())
            && is_water(pos.north())
            && is_water(pos.south()))
    }

    /// Vanilla `Biome.shouldSnow`: snow falls here and a snow layer could sit on what's below.
    fn should_snow(&self, weather: &BiomeWeather, pos: &BlockPos) -> bool {
        if weather.precipitation_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
            != Precipitation::Snow
            || !self.is_within_build_height(pos)
            || self.get_block_light_level(pos).unwrap_or(0) >= 10
        {
            return false;
        }
        let state = self.get_block_state(pos);
        (state.is_air() || state.id.to_block() == &Block::SNOW)
            && crate::block::blocks::snow::can_place_at(self, pos)
    }

    pub fn set_raining(&self, raining: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::WeatherChangeEvent::new(
                    world_arc, raining,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.raining != raining {
            let thunder = weather.thundering;
            weather.set_weather_parameters(0, 0, raining, thunder);
        }
    }

    /// Vanilla `Level.isThundering`.
    pub fn is_thundering(&self) -> bool {
        self.dimension.has_skylight
            && !self.dimension.has_ceiling
            && self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .thunder_strength()
                > 0.9
    }

    pub fn set_thundering(&self, thundering: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::ThunderChangeEvent::new(
                    world_arc, thundering,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.thundering != thundering {
            let raining = weather.raining;
            weather.set_weather_parameters(0, 0, raining, thundering);
        }
    }

    /// `ServerLevel.findNearestMapStructure` for random-spread structures: the nearest start of
    /// any of `structures`, searched ring by ring out to `max_search_radius` regions. With
    /// `create_reference`, starts an earlier map claimed are skipped and the found one is claimed.
    pub fn find_nearest_map_structure(
        &self,
        structures: &[impl AsRef<str>],
        origin: BlockPos,
        max_search_radius: i32,
        create_reference: bool,
    ) -> Option<BlockPos> {
        use pumpkin_data::structures::{StructureKeys, StructureSet};
        use pumpkin_world::generation::generator::structure_finder::find_nearest_structure_start_in_sets;

        // `getPlacementsForStructure`: the structures grouped by the set that places them.
        let mut scans: Vec<(usize, Vec<StructureKeys>)> = Vec::new();
        for key in structures.iter().filter_map(|name| {
            let name = name.as_ref();
            StructureKeys::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
        }) {
            let Some(index) = StructureSet::ALL
                .iter()
                .position(|set| set.structures.iter().any(|entry| entry.structure == key))
            else {
                continue;
            };
            if let Some((_, keys)) = scans.iter_mut().find(|(set, _)| *set == index) {
                keys.push(key);
            } else {
                scans.push((index, vec![key]));
            }
        }
        let searches: Vec<_> = scans
            .iter()
            .map(|(index, keys)| (&StructureSet::ALL[*index], keys.as_slice()))
            .collect();
        let server = self.server.upgrade();
        let dimension = self.dimension.minecraft_name;
        find_nearest_structure_start_in_sets(
            origin,
            &searches,
            max_search_radius,
            &self.level.world_gen(),
            &mut |structure, chunk_x, chunk_z| {
                !create_reference
                    || server.as_ref().is_none_or(|server| {
                        server
                            .structure_references
                            .try_add_reference(dimension, structure, chunk_x, chunk_z)
                    })
            },
        )
        .map(|(pos, _)| pos)
    }

    /// Gets the y position of the first non air block from the top down
    pub fn get_top_block(&self, position: Vector2<i32>) -> i32 {
        let chunk_pos = Vector2::new(position.x >> 4, position.y >> 4);
        let relative_x = (position.x & 15) as usize;
        let relative_z = (position.y & 15) as usize;

        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let height = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(
                        ChunkHeightmapType::WorldSurface,
                        position.x,
                        position.y,
                        self.dimension.min_y,
                    );

                if height >= self.dimension.min_y {
                    return height;
                }

                for y in (self.dimension.min_y..self.dimension.min_y + self.dimension.height).rev()
                {
                    if let Some(block_id) = chunk
                        .section
                        .get_block_absolute_y(relative_x, y, relative_z)
                        && !is_air(block_id)
                    {
                        return y;
                    }
                }
                self.dimension.min_y
            })
            .unwrap_or(self.dimension.min_y)
    }

    pub fn get_heightmap_height(&self, height_map: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .unwrap_or(self.min_y)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn spawn_bedrock_player(
        &self,
        base_config: &BasicConfiguration,
        player: Arc<Player>,
        server: &Arc<Server>,
    ) {
        static CREATIVE_CONTENT: std::sync::OnceLock<(
            Vec<CreativeGroupInfoPayload>,
            Vec<CreativeItemEntryPayload>,
        )> = std::sync::OnceLock::new();

        let level_info = server.level_info.load();
        let (rain_level, lightning_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        let runtime_id = player.entity_id() as u64;
        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let position = self
                .get_safe_player_spawn_position(
                    level_info.spawn_x,
                    level_info.spawn_z,
                    level_info.spawn_y,
                )
                .await;
            (position, level_info.spawn_yaw, level_info.spawn_pitch)
        };

        // Keep the server-side transform aligned with the StartGame position. In
        // particular, this ensures an early disconnect persists the real spawn.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);

        // Todo make the data less spread
        let level_settings = LevelSettings {
            seed: self.level.seed.0,
            spawn_biome_type: 0,
            custom_biome_name: String::new(),
            dimension: VarInt(0),
            generator_type: VarInt(1),
            world_gamemode: server
                .defaultgamemode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .gamemode
                .into(),
            hardcore: base_config.hardcore,
            difficulty: VarInt(level_info.difficulty as i32),
            spawn_position: BlockPos::new(
                level_info.spawn_x,
                level_info.spawn_y,
                level_info.spawn_z,
            ),
            has_achievements_disabled: false,
            editor_world_type: VarInt(0),
            is_created_in_editor: false,
            is_exported_from_editor: false,
            editor_level_migration_version: 0,
            day_cycle_stop_time: VarInt(-1),
            education_edition_offer: VarUInt(0),
            has_education_features_enabled: false,
            education_product_id: String::new(),
            rain_level,
            lightning_level,
            has_confirmed_platform_locked_content: false,
            was_multiplayer_intended: true,
            was_lan_broadcasting_intended: true,
            xbox_live_broadcast_setting: GamePublishSetting::Public,
            platform_broadcast_setting: GamePublishSetting::Public,
            commands_enabled: level_info.allow_commands,
            is_texture_packs_required: false,
            rule_data: Vec::new(),
            experiments: Experiments {
                toggles: Vec::new(),
                experiments_ever_toggled: false,
            },
            bonus_chest: false,
            has_start_with_map_enabled: false,
            // TODO Bedrock permission level are different
            permission_level: 2,
            server_simulation_distance: server
                .advanced_config
                .networking
                .bedrock
                .simulation_distance
                .get()
                .into(),
            has_locked_behavior_pack: false,
            has_locked_resource_pack: false,
            is_from_locked_world_template: false,
            is_using_msa_gamertags_only: false,
            is_from_world_template: false,
            is_world_template_option_locked: false,
            is_only_spawning_v1_villagers: false,
            is_disabling_personas: false,
            is_disabling_custom_skins: false,
            emote_chat_muted: false,
            game_version: CURRENT_BEDROCK_MC_VERSION.into(),
            limited_world_width: 0,
            limited_world_height: 0,
            new_nether: true,
            edu_shared_uri_button_name: String::new(),
            edu_shared_uri_link_uri: String::new(),
            override_force_experimental_gameplay_has_value: false,
            chat_restriction_level: 0,
            disable_player_interactions: false,
            server_editor_connection_policy: VarInt(0),
            allow_anonymous_block_drops_in_editor_worlds: false,
        };
        drop(level_info);

        let Some(client) = player.client.bedrock() else {
            return;
        };

        let start_game = CStartGame {
            entity_id: VarLong(runtime_id as _),
            runtime_entity_id: VarULong(runtime_id),
            player_gamemode: player.gamemode.load().into(),
            // Bedrock represents the local player at eye height; Pumpkin stores feet position.
            position: Vector3::new(
                position.x as f32,
                position.y as f32 + player.get_entity().entity_type.eye_height,
                position.z as f32,
            ),
            pitch,
            yaw,
            level_settings,
            level_id: String::new(),
            level_name: "Pumpkin world".to_string(),
            premium_world_template_id: String::new(),
            is_trial: false,
            // Vanilla rewind window so a tick-tagged `SetActorMotion` can replay a jump
            rewind_history_size: VarInt(40),
            server_authoritative_block_breaking: true,
            current_level_time: self.get_world_age() as _,
            enchantment_seed: VarInt(0),
            block_properties: Vec::new(),
            // TODO Make this unique
            multiplayer_correlation_id: Uuid::default().to_string(),
            enable_itemstack_net_manager: true,
            server_version: "Pumpkin Rust Server".to_string(),
            compound_id: 10,
            compound_len: VarUInt(0),
            compound_end: 0,
            block_registry_checksum: 0,
            world_template_id: Uuid::nil(),
            enable_clientside_generation: false,
            blocknetwork_ids_are_hashed: true,
            server_auth_sounds: true,
            server_join_information: None,
            telemetry: ServerTelemetryData {
                server_id: String::new(),
                scenario_id: String::new(),
                world_id: String::new(),
                owner_id: String::new(),
            },
        };
        client.send_packet(&CJigsawStructureData).await;
        client.send_packet(&CVoxelShapes).await;
        if let Ok(data) = client.serialize_packet(&start_game) {
            client.send_game_packet(data).await;
        }

        if let Ok(data) = client.serialize_packet(&CBiomeDefinitionList) {
            client.send_game_packet(data).await;
        }

        let item_registry = CItemRegistry {
            items: BedrockItem::ALL_BEDROCK_ITEMS
                .iter()
                .map(|b| ItemData {
                    item_name: b.registry_key.into(),
                    item_id: b.id,
                    is_component_based: b.component_based,
                    item_version: VarInt::from(match b.version {
                        BedrockItemVersion::Legacy => 0,
                        BedrockItemVersion::DataDriven => 1,
                        BedrockItemVersion::None => 2,
                    }),
                    component_data: b.definition_components.into(),
                })
                .collect::<Vec<_>>(),
        };
        if let Ok(data) = client.serialize_packet(&item_registry) {
            client.send_game_packet(data).await;
        }

        let (groups, entries) = CREATIVE_CONTENT.get_or_init(|| {
            let groups = pumpkin_data::bedrock_creative::CREATIVE_GROUPS
                .iter()
                .map(|g| {
                    let creative_category = match g.category {
                        1 => CreativeCategory::Construction,
                        2 => CreativeCategory::Nature,
                        3 => CreativeCategory::Equipment,
                        4 => CreativeCategory::Items,
                        5 => CreativeCategory::ItemCommandOnly,
                        _ => CreativeCategory::Undefined,
                    };
                    let icon_item = if g.icon_item_id != 0 {
                        NetworkItemDescriptor {
                            id: VarInt::from(g.icon_item_id),
                            stack_size: 1,
                            aux_value: VarUInt(g.icon_item_aux_value),
                            block_runtime_id: VarInt(0),
                            nbt_data: pumpkin_nbt::Nbt::default(),
                            place_on_blocks: Vec::new(),
                            destroy_blocks: Vec::new(),
                            shield_blocking_tick: 0,
                        }
                    } else {
                        NetworkItemDescriptor::default()
                    };

                    CreativeGroupInfoPayload {
                        creative_category,
                        name: g.name.to_string(),
                        group_icon_item: icon_item,
                    }
                })
                .collect::<Vec<_>>();

            let entries = pumpkin_data::bedrock_creative::CREATIVE_ENTRIES
                .iter()
                .enumerate()
                .map(|(i, e)| CreativeItemEntryPayload {
                    id: VarUInt((i + 1) as u32),
                    item: NetworkItemDescriptor {
                        id: VarInt::from(e.item_id),
                        stack_size: 1,
                        aux_value: VarUInt(e.item_aux_value),
                        block_runtime_id: VarInt(0),
                        nbt_data: pumpkin_nbt::Nbt::default(),
                        place_on_blocks: Vec::new(),
                        destroy_blocks: Vec::new(),
                        shield_blocking_tick: 0,
                    },
                    group_index: VarUInt(e.group_index),
                })
                .collect::<Vec<_>>();

            (groups, entries)
        });
        let creative_content = CCreativeContent { groups, entries };
        if let Ok(data) = client.serialize_packet(&creative_content) {
            client.send_game_packet(data).await;
        }

        let crafting_data = pumpkin_protocol::bedrock::client::CCraftingData {
            recipes: crate::net::bedrock::recipe::crafting_data(&server.recipe_manager),
            clean_recipes: true,
        };
        if let Ok(data) = client.serialize_packet(&crafting_data) {
            client.send_game_packet(data).await;
        }

        player.on_screen_handler_opened(&player.player_screen_handler);

        {
            let mut abilities = player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(player.gamemode.load());
        };

        let entity = &player.get_entity();
        let metadata = entity.bedrock_metadata();

        let actor_data = CSetActorData {
            target_runtime_id: VarULong(runtime_id),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: HashMap::new(),
                float_entries_list: HashMap::new(),
            },
            tick: VarULong(0),
        };
        if let Ok(data) = client.serialize_packet(&actor_data) {
            client.send_game_packet(data).await;
        }
        player.send_abilities_update();

        {
            let command_dispatcher = server.command_dispatcher.load();
            client_suggestions::send_bedrock_commands_packet(&player, server, &command_dispatcher);
        };

        client
            .enqueue_client_packet(&CUpdateAttributes {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: vec![
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.1,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.1,
                        name: "minecraft:movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.02,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.02,
                        name: "minecraft:underwater_movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 1.0,
                        current_value: 0.08,
                        default_min_value: 0.0,
                        default_max_value: 1.0,
                        default_value: 0.08,
                        name: "minecraft:gravity".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 400.0,
                        current_value: 400.0,
                        default_min_value: 0.0,
                        default_max_value: 400.0,
                        default_value: 400.0,
                        name: "minecraft:air".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.living_entity.health.load(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:health".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.hunger_manager.level.load().into(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:player.hunger".to_string(),
                        modifiers: Vec::new(),
                    },
                ],
                tick: VarULong(0),
            })
            .await;

        // --- MULTIPLAYER BROADCASTING ---

        let gameprofile = &player.gameprofile;

        // 1. Broadcast the new Bedrock player to everyone else (Java + Bedrock)
        let bedrock_player_list = CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: gameprofile.id,
                entity_unique_id: VarLong(runtime_id as i64),
                username: gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: (**player.bedrock_skin.load()).clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0, 0, 0, 0],
            }],
        };

        // The tab list is server-wide, like vanilla `PlayerList`; only entity tracking is per world.
        let gamemode = player.gamemode.load();
        server.broadcast_packet_except_editioned(
            &[gameprofile.id],
            &CPlayerInfoUpdate::new(
                (PlayerInfoFlags::ADD_PLAYER
                    | PlayerInfoFlags::UPDATE_GAME_MODE
                    | PlayerInfoFlags::UPDATE_LISTED
                    | PlayerInfoFlags::UPDATE_LATENCY
                    | PlayerInfoFlags::UPDATE_LIST_PRIORITY
                    | PlayerInfoFlags::UPDATE_HAT)
                    .bits(),
                &[pumpkin_protocol::java::client::play::Player {
                    uuid: gameprofile.id,
                    actions: &[
                        PlayerAction::AddPlayer {
                            name: &gameprofile.name,
                            properties: &gameprofile.properties.load(),
                        },
                        PlayerAction::UpdateGameMode(VarInt(gamemode as i32)),
                        PlayerAction::UpdateListed(true),
                        PlayerAction::UpdateLatency(VarInt(0)),
                        PlayerAction::UpdateListOrder(VarInt(0)),
                        PlayerAction::UpdateHat(player.config.load().shows_hat()),
                    ],
                }],
            ),
            &bedrock_player_list,
        );

        // Vanilla `addNewPlayer` comes after the tab list: only players in range get the spawn.
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);

        self.send_player_equipment(&player);
        player
            .living_entity
            .send_current_equipment_attribute_modifiers();

        // 2. List the players already online, in every dimension
        for existing_player in server
            .get_all_players()
            .iter()
            .filter(|p| p.gameprofile.id != gameprofile.id)
        {
            client
                .send_packet(&existing_player.bedrock_player_list())
                .await;
        }
        // Actors come from the tracker, in range only.
        self.pair_new_player_with_tracked_entities(&player);

        player.has_played_before.store(true, Ordering::Relaxed);

        // 3. Trigger Join Event and Broadcast Join Message
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [player.get_display_name()],
        )
        .color_named(NamedColor::Yellow);

        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);
        server.plugin_manager.fire(server, &mut event).await;

        if !event.cancelled {
            server.broadcast_system_message(&event.join_message, false);
            info!("{}", event.join_message.to_pretty_console());
        }
        server.notify_update_if_op(&player);
    }

    /// Sends the Java login packet that opens the play phase.
    ///
    /// Vanilla `placeNewPlayer` sends it before `addNewPlayer`, so it has to be queued before
    /// the player joins the world: from then on ticks and broadcasts queue packets for them, and
    /// a client fails on any play packet that comes before its login.
    pub fn send_java_login(
        &self,
        base_config: &BasicConfiguration,
        player: &Player,
        server: &Server,
    ) {
        let Some(client) = player.client.java() else {
            return;
        };
        let dimensions: Vec<ResourceLocation> = server
            .dimensions
            .iter()
            .map(|d| ResourceLocation::from(d.minecraft_name))
            .collect();
        let entity_id = player.entity_id();
        let gamemode = player.gamemode.load();
        let last_death_location = player
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let level_info = self.level_info.load_full();
        let game_rules = &level_info.game_rules;
        client.try_send_packet(&CLogin::new(
            entity_id,
            base_config.hardcore,
            &dimensions,
            server
                .advanced_config
                .networking
                .java
                .max_players
                .try_into()
                .unwrap_or(u16::MAX.into()),
            server
                .advanced_config
                .networking
                .java
                .view_distance
                .get()
                .into(), //  TODO: view distance
            server
                .advanced_config
                .networking
                .java
                .simulation_distance
                .get()
                .into(), // TODO: sim view dinstance
            game_rules.reduced_debug_info,
            !game_rules.immediate_respawn,
            game_rules.limited_crafting,
            PlayerSpawnData::new(
                self.dimension.clone(),
                biome::hash_seed(self.level.seed.0), // seed
                gamemode as u8,
                player
                    .previous_gamemode
                    .load()
                    .map_or(-1, |gamemode| gamemode as i8),
                false,
                self.is_flat(),
                last_death_location,
                VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                self.sea_level.into(),
            ),
            server.advanced_config.networking.java.online_mode,
            // This should stay true even when reports are disabled.
            // It prevents the annoying popup when joining the server.
            true,
        ));
    }

    #[expect(clippy::too_many_lines)]
    pub async fn spawn_java_player(
        &self,
        base_config: &BasicConfiguration,
        player: &Arc<Player>,
        server: &Arc<Server>,
    ) {
        // This code follows the vanilla packet order; the login packet went out in `send_java_login`.
        let entity_id = player.entity_id();
        let gamemode = player.gamemode.load();
        debug!(
            "spawning player {}, entity id {}",
            player.gameprofile.name, entity_id
        );

        let Some(client) = player.client.java() else {
            return;
        };

        // Vanilla `placeNewPlayer` sends the tab list before `addNewPlayer`: a Java client drops
        // a player spawn whose info entry is missing, leaving that player invisible.
        let gameprofile = &player.gameprofile;
        let bedrock_player_list = CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: gameprofile.id,
                entity_unique_id: VarLong(entity_id as i64),
                username: gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: (**player.bedrock_skin.load()).clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0, 0, 0, 0],
            }],
        };

        let player_actions = [
            PlayerAction::AddPlayer {
                name: &gameprofile.name,
                properties: &gameprofile.properties.load(),
            },
            PlayerAction::UpdateGameMode(VarInt(gamemode as i32)),
            PlayerAction::UpdateListed(true),
            PlayerAction::UpdateLatency(VarInt(0)),
            PlayerAction::UpdateListOrder(VarInt(0)),
            PlayerAction::UpdateHat(player.config.load().shows_hat()),
        ];
        let java_player = [pumpkin_protocol::java::client::play::Player {
            uuid: gameprofile.id,
            actions: &player_actions,
        }];
        let player_info_update = CPlayerInfoUpdate::new(Self::TAB_LIST_ADD_FLAGS, &java_player);

        // The tab list is server-wide, like vanilla `PlayerList`; only entity tracking is per world.
        server.broadcast_editioned(&player_info_update, &bedrock_player_list);

        // If the player has a custom tab_list_name, send an update for it
        if let Some(tab_list_name) = player.get_tab_list_name() {
            let actions = [PlayerAction::UpdateDisplayName(Some(&tab_list_name))];
            let java_player = [pumpkin_protocol::java::client::play::Player {
                uuid: gameprofile.id,
                actions: &actions,
            }];
            server.broadcast_packet_all(&CPlayerInfoUpdate::new(
                PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                &java_player,
            ));
        }

        // Here, we send all the infos of players who already joined, in every dimension.
        let mut players_tab_list_names = Vec::new();
        {
            let players = server.get_all_players();
            let mut data_to_process = Vec::new();
            for p in players
                .iter()
                .filter(|p| p.gameprofile.id != player.gameprofile.id)
            {
                let props_guard = p.gameprofile.properties.load();
                data_to_process.push((props_guard, p));
            }

            let mut current_player_data = Vec::new();
            for (properties, player) in &data_to_process {
                let chat_session = player
                    .chat_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tab_list_name = player.get_tab_list_name();

                let mut player_actions = vec![PlayerAction::AddPlayer {
                    name: &player.gameprofile.name,
                    properties,
                }];

                if base_config.allow_chat_reports {
                    let initialized = chat_session.session_id != uuid::Uuid::nil()
                        && !chat_session.public_key.is_empty()
                        && !chat_session.signature.is_empty();
                    player_actions.push(PlayerAction::InitializeChat(initialized.then(|| {
                        InitChat {
                            session_id: chat_session.session_id,
                            expires_at: chat_session.expires_at,
                            public_key: chat_session.public_key.clone(),
                            signature: chat_session.signature.clone(),
                        }
                    })));
                }

                player_actions.extend([
                    PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
                    PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
                    PlayerAction::UpdateLatency(VarInt(
                        player.tab_list_latency.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateListOrder(VarInt(
                        player.tab_list_order.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateHat(player.config.load().shows_hat()),
                ]);
                drop(chat_session);

                current_player_data.push((&player.gameprofile.id, player_actions));

                // Collect tab_list_names for sending later
                if tab_list_name.is_some() {
                    players_tab_list_names.push((player.gameprofile.id, tab_list_name));
                }
            }

            let mut action_flags = PlayerInfoFlags::ADD_PLAYER
                | PlayerInfoFlags::UPDATE_LISTED
                | PlayerInfoFlags::UPDATE_LATENCY
                | PlayerInfoFlags::UPDATE_LIST_PRIORITY
                | PlayerInfoFlags::UPDATE_GAME_MODE
                | PlayerInfoFlags::UPDATE_HAT;
            if base_config.allow_chat_reports {
                action_flags |= PlayerInfoFlags::INITIALIZE_CHAT;
            }

            let entries = current_player_data
                .iter()
                .map(|(id, actions)| java::client::play::Player {
                    uuid: **id,
                    actions,
                })
                .collect::<Vec<_>>();

            debug!("Sending player info to {}", player.gameprofile.name);
            client
                .enqueue_client_packet(&CPlayerInfoUpdate::new(action_flags.bits(), &entries))
                .await;

            // Send tab_list_names for existing players with custom names
            for (player_id, tab_list_name) in &players_tab_list_names {
                if let Some(name) = tab_list_name {
                    let actions = [PlayerAction::UpdateDisplayName(Some(name))];
                    let java_player = [pumpkin_protocol::java::client::play::Player {
                        uuid: *player_id,
                        actions: &actions,
                    }];
                    client
                        .enqueue_client_packet(&CPlayerInfoUpdate::new(
                            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                            &java_player,
                        ))
                        .await;
                }
            }
        };

        self.pair_new_player_with_tracked_entities(player);

        // Send the current ticking state to the new player so they are in sync.
        server.tick_rate_manager.update_joining_player(player);

        // Permissions, i.e. the commands a player may use.
        player.send_permission_lvl_update();

        // Difficulty of the world
        player.send_difficulty_update();
        {
            let command_dispatcher = server.command_dispatcher.load();

            client_suggestions::send_c_commands_packet(player, server, &command_dispatcher);
        };
        if client.version.load() < JavaMinecraftVersion::V_1_20_2
            && client.version.load() >= JavaMinecraftVersion::V_1_13
        {
            let tags = server.datapack_manager.network_tags();
            let packet = pumpkin_protocol::java::client::play::CUpdateTagsPlay::new(&tags);
            client.send_packet(&packet).await;
        }

        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let info = &self.level_info.load();
            let position = self
                .get_safe_player_spawn_position(info.spawn_x, info.spawn_z, info.spawn_y)
                .await;
            (position, info.spawn_yaw, info.spawn_pitch)
        };

        // Load chunks around the real spawn position before teleporting the client there.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);
        chunker::update_position(player);

        // Vanilla `addNewPlayer`, after the tab list: the tracker pairs the player only with
        // players in range. Client options go in first so they are part of the pairing data.
        player.send_client_information();
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);

        let center_chunk = player.living_entity.entity.chunk_pos.load();
        let chunk = self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await;
        if let Some(server) = self.server.upgrade() {
            let mut event =
                crate::plugin::world::chunk_send::ChunkSend::new(player.world(), chunk.clone());
            server.plugin_manager.fire(&server, &mut event).await;
            if event.cancelled {
                player.awaiting_java_spawn.store(false, Ordering::Relaxed);
                return;
            }
        }
        client.send_chunks(std::slice::from_ref(&chunk)).await;
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_sent_out_of_band(center_chunk, &chunk);

        debug!("Sending player teleport to {}", player.gameprofile.name);
        player.request_teleport(position, yaw, pitch);
        player.awaiting_java_spawn.store(false, Ordering::Relaxed);

        player.send_abilities_update();

        // Sync selected slot
        player.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
            player.get_inventory().get_selected_slot() as i8,
        ));
        crate::server::recipe::SynchronizedRecipes::new(&server.recipe_manager).send_to(player);

        if client.version.load() >= JavaMinecraftVersion::V_1_20_2 {
            // Start waiting for level chunks. Sets the "Loading Terrain" screen (Added in 1.20.2)
            debug!("Sending waiting chunks to {}", player.gameprofile.name);
            client
                .send_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0))
                .await;
        }

        self.worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .init_client(client);

        // Sends initial time
        player.send_time(self);

        // Sends initial scoreboard state
        player.initialize_scoreboard();

        client
            .send_packet(&self.default_spawn_position_packet())
            .await;

        self.send_weather(player);

        let player_bossbars = server
            .bossbars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_player_bars(&player.gameprofile.id)
            .map(|bars| bars.into_iter().cloned().collect::<Vec<_>>());
        if let Some(bossbars) = player_bossbars {
            for bossbar in &bossbars {
                player.send_bossbar(bossbar);
            }
        }

        player.has_played_before.store(true, Ordering::Relaxed);
        player.on_screen_handler_opened(&player.player_screen_handler);

        player.send_active_effects();
        player.send_air_supply();
        self.send_player_equipment(player);
        player
            .living_entity
            .send_current_equipment_attribute_modifiers();

        if let crate::net::ClientPlatform::Java(java_client) = player.client.as_ref()
            && server.advanced_config.recipe.send_recipes
            && java_client.version.load() >= JavaMinecraftVersion::V_1_21_2
        {
            player.send_initial_recipe_book();
        }
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [player.get_display_name()],
        )
        .color_named(NamedColor::Yellow);
        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);

        server.plugin_manager.fire(server, &mut event).await;

        if !event.cancelled {
            server.broadcast_system_message(&event.join_message, false);
            // TODO: Switch to structured logging, e.g. info!(player = %name, "connected")
            info!("{}", event.join_message.to_pretty_console());
        }
        server.notify_update_if_op(player);
    }

    fn send_player_equipment(&self, from: &Player) {
        let held_item = from.inventory.held_item();
        let mut equipment_list = vec![(EquipmentSlot::MAIN_HAND.discriminant(), held_item.clone())];

        let equipment_guard = from
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (slot, item_stack) in &equipment_guard.equipment {
            equipment_list.push((slot.discriminant(), item_stack.clone()));
        }
        drop(equipment_guard);

        // Vanilla's first `detectEquipmentUpdates` compares against empty slots, so it only
        // reports the filled ones.
        let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
            .iter()
            .filter(|(_, stack)| !stack.is_empty())
            .map(|(slot, stack)| (*slot, ItemStackSerializer::from(stack.clone())))
            .collect();
        let has_java_equipment = !equipment.is_empty();
        let je_packet = CSetEquipment::new(from.entity_id().into(), equipment);

        let be_mob_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (from.entity_id() as u64).into(),
            item: (&held_item).into(),
            slot: 0,
            selected_slot: 0,
            container_id: 0,
        };
        let be_offhand_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (from.entity_id() as u64).into(),
            item: (&from.inventory.get_slot(
                pumpkin_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT,
            ))
                .into(),
            slot: 0,
            selected_slot: 0,
            container_id: 119,
        };
        let be_armor_equipment = from.living_entity.bedrock_armor_packet(&[]);

        if has_java_equipment {
            self.send_to_tracking_players_editioned(
                from.get_entity(),
                &je_packet,
                &be_mob_equipment,
            );
        } else {
            self.send_to_tracking_players_bedrock(from.get_entity(), &be_mob_equipment);
        }
        self.send_to_tracking_players_bedrock(from.get_entity(), &be_offhand_equipment);
        self.send_to_tracking_players_bedrock(from.get_entity(), &be_armor_equipment);
    }

    /// Vanilla `ClientboundSetDefaultSpawnPositionPacket(level.getRespawnData())`: always the
    /// world spawn, which compasses point at, never the player's own respawn point.
    pub fn default_spawn_position_packet(&self) -> CPlayerSpawnPosition {
        let info = self.level_info.load();
        // The world spawn is always an overworld position here (see `respawn_player_now`).
        CPlayerSpawnPosition::new(
            BlockPos::new(info.spawn_x, info.spawn_y, info.spawn_z),
            info.spawn_yaw,
            info.spawn_pitch,
            Dimension::OVERWORLD.minecraft_name.to_owned(),
        )
    }

    /// Rain and thunder levels for a client that just made this level; sent only while raining.
    fn send_weather(&self, player: &Player) {
        let (is_raining, rain_level, thunder_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                weather.is_raining(),
                weather.rain_level,
                weather.thunder_strength(),
            )
        };
        if is_raining {
            player.try_send_client_packet(&CGameEvent::new(GameEvent::BeginRaining, 0.0));
            player.try_send_client_packet(&CGameEvent::new(GameEvent::RainLevelChange, rain_level));
            player.try_send_client_packet(&CGameEvent::new(
                GameEvent::ThunderLevelChange,
                thunder_level,
            ));
        }
    }

    /// Vanilla `PlayerList.sendLevelInfo`: the client made a new level, so it needs the
    /// border, clock and weather again.
    pub fn send_world_info(&self, player: &Arc<Player>) {
        if let ClientPlatform::Java(client) = player.client.as_ref() {
            self.worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .init_client(client);
        }

        player.send_time(self);
        player.try_send_client_packet(&self.default_spawn_position_packet());
        self.send_weather(player);

        if let ClientPlatform::Java(client) = player.client.as_ref()
            && client.version.load() >= JavaMinecraftVersion::V_1_20_2
        {
            player.try_send_client_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0));
        }
        if let Some(server) = self.server.upgrade() {
            server.tick_rate_manager.update_joining_player(player);
        }

        player.send_client_information();
        // The client just re-created the player entity (respawn or dimension change), so
        // it dropped its entity data; push it again or things like the second skin layer
        // stay hidden until the next change.
        player.get_entity().refresh_synced_data();

        chunker::update_position(player);
        // Update commands

        player.set_health(20.0);
    }

    /// Vanilla `level.explode(source, ...)`: `source` is skipped by the blast and attributed
    /// in its damage source.
    pub fn explode(
        self: &Arc<Self>,
        source: Option<&dyn EntityBase>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        self.explode_with_calculator(source, position, power, interaction, None);
    }

    /// An explosion that also sets fire, like vanilla's `level.explode(..., fire = true, ...)`.
    pub fn explode_with_fire(
        self: &Arc<Self>,
        source: Option<&dyn EntityBase>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let explosion = Explosion::new(power, position, block_interaction)
            .with_source(source)
            .with_fire();
        self.run_explosion(&explosion, position, power);
    }

    /// [`Self::explode_with_fire`] hurting entities with `damage_type`.
    pub fn explode_with_fire_and_damage_type(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
        damage_type: DamageType,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let mut explosion = Explosion::new(power, position, block_interaction)
            .with_fire()
            .with_damage_type(damage_type);
        if let Some(calc) = damage_calculator {
            explosion = explosion.with_damage_calculator(calc);
        }
        self.run_explosion(&explosion, position, power);
    }

    pub fn explode_with_calculator(
        self: &Arc<Self>,
        source: Option<&dyn EntityBase>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let mut explosion = Explosion::new(power, position, block_interaction).with_source(source);
        if let Some(calc) = damage_calculator {
            explosion = explosion.with_damage_calculator(calc);
        }
        self.run_explosion(&explosion, position, power);
    }

    pub fn explode_tnt_minecart(
        self: &Arc<Self>,
        source: &dyn EntityBase,
        position: Vector3<f64>,
        power: f32,
    ) {
        let block_interaction = self.get_block_interaction(ExplosionInteraction::Tnt);
        let explosion = Explosion::new(power, position, block_interaction)
            .with_source(Some(source))
            .preserving_rails();
        self.run_explosion(&explosion, position, power);
    }

    #[must_use]
    pub fn get_block_interaction(&self, interaction: ExplosionInteraction) -> BlockInteraction {
        let game_rules = &self.level_info.load().game_rules;
        match interaction {
            ExplosionInteraction::None => BlockInteraction::Keep,
            ExplosionInteraction::Block => {
                Self::get_destroy_type(game_rules.block_explosion_drop_decay)
            }
            ExplosionInteraction::Mob => {
                if game_rules.mob_griefing {
                    Self::get_destroy_type(game_rules.mob_explosion_drop_decay)
                } else {
                    BlockInteraction::Keep
                }
            }
            ExplosionInteraction::Tnt => {
                Self::get_destroy_type(game_rules.tnt_explosion_drop_decay)
            }
            ExplosionInteraction::Trigger => BlockInteraction::TriggerBlock,
        }
    }

    #[must_use]
    pub const fn get_destroy_type(drop_decay: bool) -> BlockInteraction {
        if drop_decay {
            BlockInteraction::DestroyWithDecay
        } else {
            BlockInteraction::Destroy
        }
    }

    pub(crate) fn run_explosion(
        self: &Arc<Self>,
        explosion: &Explosion,
        position: Vector3<f64>,
        power: f32,
    ) {
        let mut event = crate::plugin::api::events::entity::entity_explode::EntityExplodeEvent::new(
            explosion.source_id().unwrap_or(0),
            position,
            power,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        let (block_count, hit_players) = explosion.explode(self);
        let particle = if explosion.is_small() {
            explosion.small_particle
        } else {
            explosion.large_particle
        };
        let sound = IdOr::<SoundEvent>::Id(explosion.sound as u16);
        for player in self.players.load().iter() {
            if player.position().squared_distance_to_vec(&position) >= 4096.0 {
                continue;
            }
            player.try_send_client_packet(&CExplosion::new(
                position,
                power,
                block_count as i32,
                hit_players.get(&player.entity_id()).copied(),
                VarInt(particle as i32),
                sound.clone(),
            ));
        }
    }

    pub(crate) fn despawn_dead_java_player_for_bedrock(&self, subject: &Entity) {
        let Some(player) = self.get_player_by_id(subject.entity_id) else {
            return;
        };
        if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
            self.broadcast_to_chunk_bedrock(
                subject.chunk_pos.load(),
                &CRemoveActor::new(VarLong(subject.entity_id.into())),
            );
        }
    }

    async fn refresh_java_player_for_bedrock(&self, subject: &Player) {
        if !matches!(subject.client.as_ref(), ClientPlatform::Java(_)) {
            return;
        }

        let (player_list, add_player) = subject.bedrock_spawn_packets();
        let remove = CRemoveActor::new(VarLong(subject.entity_id().into()));

        let Some(tracked) = self.entity_tracker.get_tracked_entity(subject.entity_id()) else {
            return;
        };
        for recipient in self.players.load().iter() {
            if tracked.is_seen_by(&recipient.gameprofile.id)
                && let ClientPlatform::Bedrock(client) = recipient.client.as_ref()
            {
                client.send_packet(&remove).await;
                client.send_packet(&player_list).await;
                client.send_packet(&add_player).await;
            }
        }
    }

    /// Respawns the player, ignoring requests that arrive while a respawn is still running.
    /// Vanilla respawns on the main thread, so a second request already finds the player alive;
    /// here two concurrent respawns could both use the respawn anchor.
    pub async fn respawn_player(self: &Arc<Self>, player: &Arc<Player>, alive: bool) {
        if player.respawning.swap(true, Ordering::AcqRel) {
            return;
        }
        self.respawn_player_now(player, alive).await;
        player.respawning.store(false, Ordering::Release);
    }

    #[allow(clippy::too_many_lines)]
    async fn respawn_player_now(self: &Arc<Self>, player: &Arc<Player>, alive: bool) {
        let last_death_location = player
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let data_kept = u8::from(alive);

        let server = self.server.upgrade();
        let default_world = server.as_ref().map_or_else(
            || self.clone(),
            |s| s.get_world_from_dimension(&Dimension::OVERWORLD),
        );

        // Copy spawn info from default world level_info to avoid holding lock across await
        let (spawn_x, spawn_y, spawn_z, spawn_yaw, spawn_pitch, keep_inventory) = {
            let info = default_world.level_info.load();
            (
                info.spawn_x,
                info.spawn_y,
                info.spawn_z,
                info.spawn_yaw,
                info.spawn_pitch,
                info.game_rules.keep_inventory,
            )
        };

        // Get respawn position and dimension
        let (position, yaw, pitch, respawn_dimension) = if let Some(respawn) =
            player.calculate_respawn_point(!alive).await
        {
            (
                respawn.position,
                respawn.yaw,
                respawn.pitch,
                respawn.dimension,
            )
        } else {
            // Vanilla `PlayerList.respawn`: a missing respawn block, forced or not, isn't
            // copied to the respawned player.
            let missing_respawn_block = player
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .is_some();
            if missing_respawn_block {
                player
                    .send_client_packet(&CGameEvent::new(GameEvent::NoRespawnBlockAvailable, 0.0))
                    .await;
            }

            // Search around the world spawn for a safe position.
            let position = default_world
                .get_safe_player_spawn_position(spawn_x, spawn_z, spawn_y)
                .await;

            (
                position,
                spawn_yaw,
                spawn_pitch,
                default_world.dimension.clone(),
            )
        };

        let mut spawn_loc_event = crate::plugin::api::events::player::player_spawn_location::PlayerSpawnLocationEvent::new(
            player.clone(),
            position,
        );
        if let Some(ref s) = server {
            s.plugin_manager.fire(s, &mut spawn_loc_event).await;
        }
        let position = spawn_loc_event.spawn_pos;

        // Candidate destination world for a cross-dimension respawn.
        let candidate_world = if respawn_dimension == self.dimension {
            None
        } else {
            server.as_ref().map_or_else(
                || {
                    warn!("Could not get server for cross-dimension respawn");
                    None
                },
                |s| {
                    let worlds = s.worlds.load();
                    worlds
                        .iter()
                        .find(|w| w.dimension == respawn_dimension)
                        .cloned()
                },
            )
        };

        // Fire PlayerChangeWorldEvent (cancellable) before the transfer; it runs before
        // the non-cancellable PlayerRespawnEvent, which observes the resolved world.
        let (resolved_world, position, yaw, pitch) = if let Some(new_world) = candidate_world {
            if let Some(ref s) = server {
                let mut event = PlayerChangeWorldEvent {
                    player: player.clone(),
                    previous_world: self.clone(),
                    new_world: new_world.clone(),
                    position,
                    yaw,
                    pitch,
                    cancelled: false,
                };
                s.plugin_manager.fire(s, &mut event).await;

                if event.cancelled {
                    (None, position, yaw, pitch)
                } else {
                    let destination = event.new_world;
                    let position = event.position;
                    let yaw = event.yaw;
                    let pitch = event.pitch;

                    // Skip the transfer if redirected back to the current world.
                    if destination.uuid != self.uuid {
                        debug!(
                            "Cross-dimension respawn: {} -> {}",
                            self.dimension.minecraft_name, destination.dimension.minecraft_name
                        );

                        // Detach from the old world before publishing into the new one, so no
                        // observer sees the player in a world whose chunk manager doesn't match.
                        self.remove_player(player, false).await;
                        player.unload_watched_chunks(self).await;
                        player.change_world_chunks(&self.level, &destination);
                        player.living_entity.entity.set_world(destination.clone());
                        destination.players.rcu(|current_list| {
                            let mut new_list = (**current_list).clone();
                            new_list.push(player.clone());
                            new_list
                        });
                        destination.update_sleeping_player_list();
                    }

                    (Some(destination), position, yaw, pitch)
                }
            } else {
                warn!("Server dropped during cross-dimension respawn");
                (None, position, yaw, pitch)
            }
        } else {
            if respawn_dimension != self.dimension {
                warn!(
                    "Target world {:?} not found, using world spawn in {:?}",
                    respawn_dimension, self.dimension
                );
            }
            (None, position, yaw, pitch)
        };

        // Cancelled or unresolved cross-dimension respawns fall back to the current
        // world's spawn below; otherwise the resolved values from the event apply.
        let (target_world, position, yaw, pitch) = resolved_world.as_ref().map_or_else(
            || (self.clone(), position, yaw, pitch),
            |new_world| (new_world.clone(), position, yaw, pitch),
        );

        // Notify plugins that the player has respawned (non-cancellable).
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire(
                    &server,
                    &mut PlayerRespawnEvent::new(
                        player.clone(),
                        self.clone(),
                        target_world.clone(),
                        position,
                        yaw,
                        pitch,
                        alive,
                    ),
                )
                .await;
        }

        // Send respawn packet with target dimension (using send_packet_now to ensure proper order)
        player
            .send_client_packet(&CRespawn::new(
                PlayerSpawnData::new(
                    target_world.dimension.clone(),
                    biome::hash_seed(target_world.level.seed.0),
                    player.gamemode.load() as u8,
                    player.gamemode.load() as i8,
                    false,
                    target_world.is_flat(),
                    last_death_location,
                    VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                    target_world.sea_level.into(),
                ),
                data_kept,
            ))
            .await;

        // Java clients get the world spawn from `send_world_info` below, like vanilla.
        if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
            let spawn_block_pos = BlockPos(Vector3::new(
                position.x.round() as i32,
                position.y.round() as i32,
                position.z.round() as i32,
            ));
            let bedrock_dimension = match target_world.dimension.minecraft_name {
                "minecraft:the_nether" => 1,
                "minecraft:the_end" => 2,
                _ => 0,
            };
            if let Ok(data) =
                client.serialize_packet(&pumpkin_protocol::bedrock::client::CSetSpawnPosition {
                    spawn_position_type:
                        pumpkin_protocol::bedrock::client::SpawnPositionType::WorldRespawn,
                    block_position: spawn_block_pos,
                    dimension_type: bedrock_dimension.into(),
                    spawn_block_pos,
                })
            {
                client.send_game_packet(data).await;
            }
        }

        // Vanilla `restartClientLoadTimerAfterRespawn`: invulnerable and still until loaded
        player.set_client_loaded(false);

        player.send_permission_lvl_update();

        // Vanilla `restoreFrom`: a player back from the credits keeps health, food, effects,
        // inventory and experience; the new client player needs all of them sent again.
        if alive {
            player
                .last_sent_health
                .store(crate::entity::player::LAST_SENT_HEALTH_UNSENT);
            player.last_sent_xp.store(-1, Ordering::Relaxed);
            player.send_active_effects();
        } else if !keep_inventory {
            player.total_experience.store(0, Ordering::Relaxed);
            player.set_experience(0, 0.0, 0);
            player.inventory.clear();
        }

        player.get_entity().set_pos(position);
        player.get_entity().set_rotation(yaw, pitch);
        player.get_entity().last_pos.store(position);
        if !alive {
            // Restore health last so pickups only resume at the respawn position.
            player.living_entity.reset_state();
            player.hunger_manager.restart();
        }

        // TODO: difficulty, exp bar, status effect

        // Registered after positioning; a same-dimension respawn keeps its client entities.
        if target_world.uuid == self.uuid {
            // Clients never remove a dead entity themselves, so viewers would keep the corpse.
            target_world
                .entity_tracker
                .respawn_entity(&(player.clone() as Arc<dyn EntityBase>), &target_world);
        } else {
            target_world.add_arriving_player(player);
            target_world
                .entity_tracker
                .repair_respawned_player(player, &target_world);
        }

        // Load chunks and send world info FIRST (before teleport packet)
        target_world.send_world_info(player);
        target_world.send_center_chunk(player).await;

        // Send teleport packet after at least the center chunk was delivered
        player.request_teleport(position, yaw, pitch);

        let respawn_point = player
            .respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !alive
            && let Some(respawn_point) = respawn_point
            && let Some(server) = &server
            && server
                .get_world_from_dimension(&respawn_point.dimension)
                .get_block(&respawn_point.position)
                == &Block::RESPAWN_ANCHOR
        {
            let pos = respawn_point.position.0;
            player.play_sound(
                Sound::BlockRespawnAnchorDeplete as u16,
                SoundCategory::Blocks,
                &Vector3::new(f64::from(pos.x), f64::from(pos.y), f64::from(pos.z)),
                1.0,
                1.0,
                game_random().random::<i64>(),
            );
        }

        target_world.refresh_java_player_for_bedrock(player).await;
    }

    /// Returns true if enough players are sleeping and we should skip the night.
    pub fn should_skip_night(&self) -> bool {
        let percentage = self
            .level_info
            .load()
            .game_rules
            .players_sleeping_percentage;
        let status = self
            .sleep_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.are_enough_sleeping(percentage)
            && status.are_enough_deep_sleeping(percentage, &self.players.load())
    }

    /// Vanilla `ServerLevel.canSleepThroughNights`.
    pub fn can_sleep_through_nights(&self) -> bool {
        self.level_info
            .load()
            .game_rules
            .players_sleeping_percentage
            <= 100
    }

    /// Vanilla `ServerLevel.updateSleepingPlayerList`.
    pub fn update_sleeping_player_list(&self) {
        let players = self.players.load();
        if players.is_empty() {
            return;
        }
        let changed = self
            .sleep_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update(&players);
        if changed {
            self.announce_sleep_status(&players);
        }
    }

    /// Vanilla `ServerLevel.announceSleepStatus`: how many players sleep, on the action bar.
    fn announce_sleep_status(&self, players: &[Arc<Player>]) {
        if !self.can_sleep_through_nights() {
            return;
        }
        let percentage = self
            .level_info
            .load()
            .game_rules
            .players_sleeping_percentage;
        let message = {
            let status = self
                .sleep_status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if status.are_enough_sleeping(percentage) {
                TextComponent::translate(translation::java::SLEEP_SKIPPING_NIGHT, [])
            } else {
                TextComponent::translate(
                    translation::java::SLEEP_PLAYERS_SLEEPING,
                    [
                        TextComponent::text(status.amount_sleeping().to_string()),
                        TextComponent::text(status.sleepers_needed(percentage).to_string()),
                    ],
                )
            }
        };
        for player in players {
            player.send_system_message_raw(&message, true);
        }
    }

    // NOTE: This function doesn't actually await on anything, it just spawns two tokio tasks
    /// IMPORTANT: Chunks have to be non-empty
    /// Loads the entity chunks of `chunks` and makes their entities live. `player` is the
    /// watcher that caused the load, or `None` for a forced chunk.
    fn spawn_world_entity_chunks(
        self: &Arc<Self>,
        player: Option<Arc<Player>>,
        chunks: Vec<Vector2<i32>>,
    ) {
        #[cfg(debug_assertions)]
        let inst = std::time::Instant::now();

        // Note: a player's `chunks` come from `chunker::entity_chunks`, which is
        // already ordered from closest to farthest from center. No re-sorting needed.

        let mut entity_receiver = self.level.receive_entity_chunks(chunks);
        let level = self.level.clone();
        let world = self.clone();

        let player_task = player.clone();
        let task = async move {
            'main: loop {
                let recv_result = match &player {
                    Some(player) => tokio::select! {
                        () = player.client.await_close_interrupt() => {
                            debug!("Canceling player packet processing");
                            None
                        },
                        recv_result = entity_receiver.recv() => {
                            recv_result
                        }
                    },
                    None => entity_receiver.recv().await,
                };

                let Some(chunk_weak) = recv_result else {
                    break;
                };

                let Some(chunk) = chunk_weak.upgrade() else {
                    continue;
                };

                let position = Vector2::new(chunk.x, chunk.z);

                if !level.is_chunk_watched(&position) {
                    // No longer watched: don't make its entities live. Leave the
                    // serialized data untouched so the normal unload path persists
                    // it as-is (nothing went live, so there is nothing to save).
                    trace!(
                        "Received entity chunk {:?}, but it is no longer watched; leaving it for the unload path",
                        &position
                    );
                    continue 'main;
                }

                // A chunk can be in memory before anyone watched it (an autosave loads one
                // for an entity that walked in), so this asks the chunk whether it is live
                // rather than whether this call read it from disk.
                if !chunk.live.swap(true, Relaxed) {
                    // First watcher: consume the serialized entities and make them
                    // live. The live entity list becomes the single source of
                    // truth, so the chunk's NBT is taken (cleared) to avoid keeping
                    // a duplicate copy that would be re-appended on the next unload
                    // and doubled on every reload.
                    let entity_nbts = std::mem::take(
                        &mut *chunk
                            .data
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    for entity_nbt in &entity_nbts {
                        let Some(root) =
                            load_entity_from_nbt(entity_nbt, Vector3::default(), &world)
                        else {
                            continue;
                        };
                        for entity in self_and_passengers(&root) {
                            entity.init_data_tracker();

                            // UUID-dedupes if another watcher already loaded this entity.
                            // Tracker owns pairing (spawn packets + vehicle restore).
                            world.add_entity_silent(entity.clone());
                            if let Some(player) = &player {
                                player.try_restore_vehicle(&entity);
                            }
                        }
                    }
                } else if let Some(player) = &player {
                    // Already live for other watchers: pair this player now so
                    // spawn packets and vehicle restore do not wait on a tracker tick.
                    world
                        .entity_tracker
                        .update_player_chunks(player, &world, &[position]);
                }
            }

            #[cfg(debug_assertions)]
            debug!("Chunks queued after {}ms", inst.elapsed().as_millis());
        };
        match player_task {
            Some(player) => {
                player.spawn_task(task);
            }
            None => {
                self.level.spawn_task(task);
            }
        }
    }

    /// Vanilla `ServerLevel.addWorldGenChunkEntities`: once a generated chunk is full, the
    /// entities generation kept in it join the chunk's entities.
    fn add_world_gen_chunk_entities(self: &Arc<Self>, pos: Vector2<i32>) {
        let Some(records) = self.level.read_chunk_sync(&pos, |chunk| {
            let records = std::mem::take(
                &mut *chunk
                    .entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            if !records.is_empty() {
                // The saved chunk must not hand them out a second time.
                chunk.mark_dirty(true);
            }
            records
        }) else {
            return;
        };
        if records.is_empty() {
            return;
        }
        if let Some(entity_chunk) = self.level.get_entity_chunk_sync(&pos) {
            self.add_entity_records(&entity_chunk, records);
        } else {
            let world = self.clone();
            self.level.spawn_task(async move {
                let entity_chunk = world.level.get_entity_chunk(pos).await;
                world.add_entity_records(&entity_chunk, records);
            });
        }
    }

    /// Adds saved entities to an entity chunk: spawned right away when the chunk is live, kept
    /// with its saved entities otherwise.
    fn add_entity_records(
        self: &Arc<Self>,
        entity_chunk: &pumpkin_world::level::SyncEntityChunk,
        records: Vec<NbtCompound>,
    ) {
        {
            // Checked under the data lock: a chunk going live sets `live` before it takes the
            // data, so records added here are either taken with it or spawned below.
            let mut data = entity_chunk
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !entity_chunk.live.load(Relaxed) {
                data.extend(records);
                drop(data);
                entity_chunk.mark_dirty(true);
                return;
            }
        }
        for record in &records {
            let Some(root) = load_entity_from_nbt(record, Vector3::default(), self) else {
                continue;
            };
            for entity in self_and_passengers(&root) {
                entity.init_data_tracker();
                self.add_entity_silent(entity);
            }
        }
    }

    /// Gives the full chunks around each forced chunk a watcher, so their entities load and
    /// stay loaded with no player nearby, like vanilla loads the entities of every full chunk.
    fn update_ticket_entity_chunks(
        self: &Arc<Self>,
        added: &[SimulationTicket],
        removed: &[SimulationTicket],
    ) {
        let full_area = |tickets: &[SimulationTicket]| {
            tickets
                .iter()
                .flat_map(|ticket| {
                    let (pos, radius) = (ticket.center, ticket.radius);
                    (-radius..=radius).flat_map(move |dx| {
                        (-radius..=radius).map(move |dz| Vector2::new(pos.x + dx, pos.y + dz))
                    })
                })
                .collect::<Vec<_>>()
        };
        if !added.is_empty() {
            let mut added = full_area(added);
            // Each ticket counts as a watcher of its whole full area, overlaps included.
            self.level.mark_chunks_as_newly_watched(&added);
            added.sort_unstable_by_key(|pos| (pos.x, pos.y));
            added.dedup();
            self.spawn_world_entity_chunks(None, added);
        }
        let chunks_to_clean = self.level.mark_chunks_as_not_watched(full_area(removed));
        if !chunks_to_clean.is_empty() {
            let world = self.clone();
            self.level.spawn_task(async move {
                world.remove_entities_in_chunks(&chunks_to_clean).await;
                world.level.clean_entity_chunks(&chunks_to_clean);
            });
        }
    }

    /// Gets a `Player` by an entity id
    pub fn get_player_by_id(&self, id: i32) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_id(&self.players.load_full(), id)
            .inspect(|_| entity_islands::check_reached(id))
    }

    /// Fires the event built by `event`, or returns `None` without building it when no plugin listens.
    pub fn plugin_event<E: Payload + 'static>(&self, event: impl FnOnce() -> E) -> Option<E> {
        if !self.plugins_listen::<E>() {
            return None;
        }
        let server = self.server.upgrade()?;
        let mut event = event();
        server.plugin_manager.fire_blocking(&server, &mut event);
        Some(event)
    }

    /// Whether a plugin listens to `E`.
    pub fn plugins_listen<E: Payload + 'static>(&self) -> bool {
        if let Some(plugin_manager) = self.plugin_manager.get() {
            return plugin_manager.has_handlers::<E>();
        }
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        self.plugin_manager
            .get_or_init(|| server.plugin_manager.clone())
            .has_handlers::<E>()
    }

    /// Whether a plugin cancelled the event, see [`Self::plugin_event`].
    pub fn cancelled_by_plugin<E: Payload + Cancellable + 'static>(
        &self,
        event: impl FnOnce() -> E,
    ) -> bool {
        self.plugin_event(event)
            .is_some_and(|event| event.cancelled())
    }

    /// Gets an entity by an entity id
    pub fn get_entity_by_id(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        if let Some(entity) = self.entity_index.by_id(&self.entities, id) {
            entity_islands::check_reached(id);
            return Some(entity);
        }
        for entity in self.lookup_only_entities.load().iter() {
            if entity.get_entity().entity_id == id {
                return Some(entity.clone());
            }
        }
        if let Some(player) = self
            .entity_index
            .player_by_id(&self.players.load_full(), id)
        {
            entity_islands::check_reached(id);
            return Some(player as Arc<dyn EntityBase>);
        }
        None
    }

    /// Gets a `Player` by a username
    pub fn get_player_by_name(&self, name: &str) -> Option<Arc<Player>> {
        for player in self.players.load().iter() {
            if player.gameprofile.name.eq_ignore_ascii_case(name) {
                return Some(player.clone());
            }
        }
        None
    }

    // Gets all entities at a Box
    pub fn get_all_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query(&self.entities, *aabb)
            .chain(
                self.entity_index
                    .query_players(self.players.load_full(), *aabb)
                    .map(|p| p as Arc<dyn EntityBase>),
            )
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    // Gets all non Player entities at a Box
    pub fn get_entities_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query(&self.entities, *aabb)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    /// Non-player entities at a box whose type passes `filter`. Only those count as reached,
    /// which a typed tick reach relies on.
    pub fn get_entities_of_types_at_box(
        &self,
        aabb: &BoundingBox,
        filter: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query_matching(&self.entities, *aabb, |entity| {
                filter(entity.get_entity().entity_type)
            })
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    /// The ender dragon parts intersecting `aabb`, which vanilla `Level.getEntities` appends to
    /// its result. They are lookup-only here, so the spatial index does not hold them.
    pub fn get_dragon_parts_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.lookup_only_entities
            .load()
            .iter()
            .filter(|part| {
                let part = part.get_entity();
                !part.is_removed() && part.bounding_box.load().intersects(aabb)
            })
            .cloned()
            .collect()
    }

    /// Entities and players whose bounding box intersects `aabb`, like vanilla
    /// `Level.getEntities`, which also returns players.
    pub fn get_entities_and_players_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        let mut entities = self.get_entities_at_box(aabb);
        entities.extend(
            self.get_players_at_box(aabb)
                .into_iter()
                .map(|player| player as Arc<dyn EntityBase>),
        );
        entities
    }

    // Gets all Player entities at a Box
    pub fn get_players_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<Player>> {
        self.entity_index
            .query_players(self.players.load_full(), *aabb)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
            .collect()
    }

    /// Retrieves a player by their unique UUID.
    ///
    /// This function searches the world's active player list for a player with the specified UUID.
    /// If found, it returns an `Arc<Player>` reference to the player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the player to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not.
    pub fn get_player_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_uuid(&self.players.load_full(), id)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
    }

    /// Retrieves an entity by their unique UUID.
    ///
    /// This function searches the world's entities for one with the specified UUID.
    /// If found, it returns an `Arc<dyn EntityBase>` reference to that entity. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the entity to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<dyn EntityBase>>` containing the player if found, or `None` if not.
    pub fn get_entity_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<dyn EntityBase>> {
        self.entity_index
            .by_uuid(&self.entities, id)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
    }

    /// Gets a list of players whose location equals the given position in the world.
    ///
    /// It iterates through the players in the world and checks their location. If the player's location matches the
    /// given position, it will add this to a `Vec` which it later returns. If no
    /// player was found in that position, it will just return an empty `Vec`.
    ///
    /// # Arguments
    ///
    /// * `position`: The position the function will check.
    pub fn get_players_by_pos(&self, position: BlockPos) -> Vec<Arc<Player>> {
        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_block_pos = player.get_entity().block_pos.load().0;
                (position.0.x == player_block_pos.x
                    && position.0.y == player_block_pos.y
                    && position.0.z == player_block_pos.z)
                    .then(|| Arc::clone(player))
            })
            .collect::<_>()
    }

    /// Gets the nearby players around a given world position.
    /// It "creates" a sphere and checks if whether players are inside
    /// and returns a `HashMap` where the UUID is the key and the `Player`
    /// object is the value.
    ///
    /// # Arguments
    /// * `pos`: The center of the sphere.
    /// * `radius`: The radius of the sphere. The higher the radius, the more area will be checked (in every direction).
    pub fn get_nearby_players(&self, pos: Vector3<f64>, radius: f64) -> Vec<Arc<Player>> {
        let radius_squared = radius.powi(2);

        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_pos = player.get_entity().pos.load();
                (player_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(player.entity_id());
                    player.clone()
                })
            })
            .collect()
    }

    pub fn get_nearby_entities(
        &self,
        pos: Vector3<f64>,
        radius: f64,
    ) -> HashMap<uuid::Uuid, Arc<dyn EntityBase>> {
        let radius_squared = radius.powi(2);

        self.entities
            .load()
            .iter()
            .filter_map(|entity| {
                let entity_pos = entity.get_entity().pos.load();
                (entity_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(entity.get_entity().entity_id);
                    (entity.get_entity().entity_uuid, entity.clone())
                })
            })
            .collect()
    }

    /// Closest player that satisfies `predicate`. Unlike [`Self::get_closest_player`], a nearer
    /// player failing the predicate does not hide a farther one that passes it.
    pub fn get_nearest_player(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        predicate: impl Fn(&Arc<Player>) -> bool,
    ) -> Option<Arc<Player>> {
        self.get_nearby_players(pos, radius)
            .into_iter()
            .filter(|player| predicate(player))
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    /// Closest entity that satisfies `predicate`. See [`Self::get_nearest_player`] for why this is
    /// not [`Self::get_closest_entity`] followed by a check.
    pub fn get_nearest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
        predicate: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearby_entities(pos, radius)
            .into_values()
            .filter(|entity| {
                entity_types.is_none_or(|types| types.contains(&entity.get_entity().entity_type))
                    && predicate(entity)
            })
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    pub fn get_closest_player(&self, pos: Vector3<f64>, radius: f64) -> Option<Arc<Player>> {
        self.get_nearest_player(pos, radius, |_| true)
    }

    /// Gets the closest entity to a position, with optional filtering by entity type.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `entity_types` - Optional array of entity types to filter by. If None, all entity types are included.
    ///
    /// # Returns
    ///
    /// The closest entity that matches the filter criteria, or None if no entities are found.
    pub fn get_closest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearest_entity(pos, radius, entity_types, |_| true)
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition and are
    /// present in the provided [`BoundingBox`].
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `bounding_box`: The bounding box to filter any added entities.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_in_box_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        bounding_box: BoundingBox,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        for player in self
            .entity_index
            .query_players(self.players.load_full(), bounding_box)
        {
            if predicate(player.as_ref()) {
                entity_islands::check_reached(player.entity_id());
                list.push(player);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
        for entity in self.entity_index.query(&self.entities, bounding_box) {
            if predicate(entity.as_ref()) {
                entity_islands::check_reached(entity.get_entity().entity_id);
                list.push(entity);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition.
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        // Loop the players.
        for player in self.players.load().iter() {
            if !predicate(player.as_ref()) {
                continue;
            }
            entity_islands::check_reached(player.entity_id());
            // We add the player to the list.
            list.push(player.clone());
            // Check if the list is too big.
            if list.len() > max_list_capacity {
                return;
            }
        }
        // Same with entities.
        for entity in self.entities.load().iter() {
            if !predicate(entity.as_ref()) {
                continue;
            }
            entity_islands::check_reached(entity.get_entity().entity_id);
            list.push(entity.clone());
            if list.len() > max_list_capacity {
                return;
            }
            // TODO: Implement ender dragon handling
        }
    }

    /// Adds a player to the world and broadcasts a join message if enabled.
    ///
    /// This function takes a player's UUID and an `Arc<Player>` reference.
    /// It inserts the player into the world's `current_players` map using the UUID as the key.
    /// Additionally, it broadcasts a join message to all connected players in the world.
    ///
    /// # Arguments
    ///
    /// * `player`: An `Arc<Player>` reference to the player object.
    ///
    /// The spawn functions add the player to the entity tracker once its tab list entry is out.
    pub fn add_player(&self, player: &Arc<Player>) -> Result<(), String> {
        gameplay::register_entity(player.entity_id(), || player.rng_owner_base());
        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        self.update_sleeping_player_list();
        Ok(())
    }

    /// Publishes a player from another world to this world's entity tracker. Its tab list entry
    /// is server-wide and stays from the join, like vanilla `PlayerList`.
    pub fn add_arriving_player(&self, player: &Arc<Player>) {
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
    }

    /// Sends the centre chunk ahead of the teleport and records it as held.
    pub async fn send_center_chunk(&self, player: &Player) {
        let ClientPlatform::Java(java_client) = player.client.as_ref() else {
            return;
        };
        let center_chunk = player.get_entity().chunk_pos.load();
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        let chunk = self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await;
        // A cancelled `ChunkSend` keeps the chunk pending -> the batch path fires it again,
        // and parks it for a later retry if cancelled there too.
        if java_client
            .send_chunks(std::slice::from_ref(&chunk))
            .await
            .sent
            .contains(&center_chunk)
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A world change resets the sender under this lock, after bumping the epoch,
            // so the chunk of the old world is not recorded in the new world's sender
            if player.chunk_send_epoch.load(Ordering::Relaxed) == epoch {
                sender.mark_sent_out_of_band(center_chunk, &chunk);
            }
        }
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player: &Arc<Player>) {
        self.entity_tracker
            .pair_new_player_with_tracked_entities(player, self);
    }

    /// Removes a player from this world and its entity tracker.
    ///
    /// `quit` is set when the player leaves the server: then it fires `PlayerLeaveEvent`, sends
    /// the leave message and removes the tab list entry for every player. A dimension change
    /// keeps the entry, because the tab list is server-wide like vanilla `PlayerList`.
    pub async fn remove_player(&self, player: &Arc<Player>, quit: bool) -> Option<Arc<Player>> {
        let mut removed_player: Option<Arc<Player>> = None;

        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            // Find the player before we filter them out
            let pos = new_list
                .iter()
                .position(|p| p.gameprofile.id == player.gameprofile.id);
            if let Some(pos) = pos {
                removed_player = Some(new_list.remove(pos));
            }
            new_list
        });
        if let Some(ref player) = removed_player {
            self.update_sleeping_player_list();
            self.entity_tracker
                .remove_entity(player.as_ref() as &dyn EntityBase, self);

            if quit && let Some(server) = self.server.upgrade() {
                let msg_comp = TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_PLAYER_LEFT,
                    translation::bedrock::MULTIPLAYER_PLAYER_LEFT,
                    [player.get_display_name()],
                )
                .color_named(NamedColor::Yellow);
                let mut event = PlayerLeaveEvent::new(player.clone(), msg_comp);
                server.plugin_manager.fire(&server, &mut event).await;
                if !event.cancelled {
                    server.broadcast_system_message(&event.leave_message, false);
                    info!("{}", event.leave_message.to_pretty_console());
                }

                // Vanilla `PlayerList.remove`, after the leave message.
                let uuid = player.gameprofile.id;
                let bedrock_remove_player = CPlayerList {
                    action: CPlayerList::ACTION_REMOVE,
                    entries: vec![PlayerListEntry {
                        uuid,
                        entity_unique_id: VarLong(player.entity_id() as i64),
                        username: player.gameprofile.name.clone(),
                        xuid: String::new(),
                        platform_chat_id: String::new(),
                        build_platform: BuildPlatform::Unknown,
                        skin: Skin::steve(),
                        is_teacher: false,
                        is_host: false,
                        is_sub_client: false,
                        player_color: [0, 0, 0, 0],
                    }],
                };
                server
                    .broadcast_editioned(&CRemovePlayerInfo::new(&[uuid]), &bedrock_remove_player);
            }
        }
        removed_player
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn spawn_entity_non_save(&self, entity: Arc<dyn EntityBase>) {
        gameplay::register_entity(entity.get_entity().entity_id, || entity.rng_owner_base());
        self.entity_tracker.add_entity(&entity, self);

        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.push(entity.clone());
            new_entities
        });
        self.record_tick_spawn(entity.get_entity().entity_id);
        self.add_pending_riders(&entity);
    }

    /// Records the sequential order of an entity spawned while an entity ticks.
    fn record_tick_spawn(&self, entity_id: i32) {
        if let Some(order) = order::next_entity_order() {
            self.tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((order, entity_id));
        }
    }

    /// Moves entities spawned by islands into sequential order, which is their next tick order.
    fn order_tick_spawns(&self) {
        let mut spawns = std::mem::take(
            &mut *self
                .tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if spawns.len() < 2 {
            return;
        }
        spawns.sort_unstable();
        let rank: FxHashMap<i32, usize> = spawns
            .iter()
            .enumerate()
            .map(|(rank, (_, entity_id))| (*entity_id, rank))
            .collect();
        self.entities.rcu(|current_entities| {
            let (mut spawned, mut kept): (Vec<_>, Vec<_>) = current_entities
                .iter()
                .cloned()
                .partition(|entity| rank.contains_key(&entity.get_entity().entity_id));
            spawned.sort_by_key(|entity| rank[&entity.get_entity().entity_id]);
            kept.append(&mut spawned);
            kept
        });
    }

    /// Adds the riders a mob queued while being finalized (vanilla `addFreshEntityWithPassengers`).
    fn add_pending_riders(&self, vehicle: &Arc<dyn EntityBase>) {
        let Some(mob) = vehicle.get_mob() else {
            return;
        };
        for rider in mob.get_mob_entity().take_pending_riders() {
            rider.init_data_tracker();
            self.add_entity_silent(rider.clone());
            vehicle.get_entity().add_passenger(vehicle.clone(), rider);
        }
        if let Some(pending) = mob.get_mob_entity().take_pending_vehicle() {
            let rider = vehicle;
            let vehicle = match pending {
                crate::entity::mob::spawn::PendingVehicle::Existing(vehicle) => vehicle,
                crate::entity::mob::spawn::PendingVehicle::New(vehicle) => {
                    vehicle.init_data_tracker();
                    self.add_entity_silent(vehicle.clone());
                    vehicle
                }
            };
            // Taken first so this mob mounts before the vehicle's other riders.
            let vehicle_riders = vehicle
                .get_mob()
                .map(|vehicle| vehicle.get_mob_entity().take_pending_riders())
                .unwrap_or_default();
            let vehicle_entity = vehicle.get_entity();
            if !vehicle_entity.is_removed() && !vehicle_entity.has_passengers() {
                vehicle_entity.add_passenger(vehicle.clone(), rider.clone());
            }
            for vehicle_rider in vehicle_riders {
                vehicle_rider.init_data_tracker();
                self.add_entity_silent(vehicle_rider.clone());
                vehicle_entity.add_passenger(vehicle.clone(), vehicle_rider);
            }
        }
    }

    /// Returns `false` when a plugin cancels the [`EntitySpawnEvent`].
    ///
    /// [`EntitySpawnEvent`]: crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent
    pub fn spawn_entity(self: &Arc<Self>, entity: Arc<dyn EntityBase>) -> bool {
        if !self.fire_entity_spawn_event(entity.as_ref()) {
            return false;
        }

        entity.init_data_tracker();
        self.add_entity_silent(entity);
        true
    }

    /// Vanilla `StructureTemplate.placeEntities`: creates an entity a structure placed, finalized
    /// with reason `STRUCTURE` when the structure asks for it.
    fn create_structure_entity(
        self: &Arc<Self>,
        StructureEntity { mut nbt, finalize }: StructureEntity,
    ) -> Option<Arc<dyn EntityBase>> {
        nbt.child_tags.remove("UUID");
        let entity = load_static_entity_from_nbt(&nbt, Vector3::default(), self)?;
        if finalize {
            crate::entity::mob::spawn::finalize_spawn(
                &entity,
                self,
                crate::entity::mob::spawn::EntitySpawnReason::Structure,
                None,
            );
        }
        Some(entity)
    }

    /// Adds the entities a structure placed outside world generation to the world.
    pub fn spawn_structure_entities(self: &Arc<Self>, entities: Vec<StructureEntity>) {
        for entity in entities {
            if let Some(entity) = self.create_structure_entity(entity) {
                self.spawn_entity(entity);
            }
        }
    }

    /// Fires [`EntitySpawnEvent`]; `false` if a plugin cancels it.
    ///
    /// [`EntitySpawnEvent`]: crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent
    pub fn fire_entity_spawn_event(self: &Arc<Self>, entity: &dyn EntityBase) -> bool {
        let mut event = crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent::new(
            entity.get_entity().entity_id,
            entity.get_entity().entity_type.id.to_string(),
            entity.get_entity().pos.load(),
            self.clone(),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        !event.cancelled
    }

    /// Fires [`CreatureSpawnEvent`], then spawns the entity; `false` if either event is cancelled.
    ///
    /// [`CreatureSpawnEvent`]: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent
    pub fn spawn_creature(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        reason: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason,
        player: Option<Arc<Player>>,
    ) -> bool {
        let base = entity.get_entity();
        let mut event = crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent::new(
            base.entity_id,
            base.entity_type.resource_name.to_string(),
            base.pos.load(),
            self.clone(),
            reason,
            player,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return false;
        }
        self.spawn_entity(entity)
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn add_entity_silent(&self, entity: Arc<dyn EntityBase>) {
        let base_entity = entity.get_entity();

        // Guard against duplicate entities with the same UUID.
        // This can happen when chunk entity data is loaded while the entity
        // already exists in the world (e.g. another player is still tracking it).
        let already_exists = self
            .entities
            .load()
            .iter()
            .any(|e| e.get_entity().entity_uuid == base_entity.entity_uuid);
        if already_exists {
            for owned in entity.get_owned_entities() {
                self.remove_lookup_only_entity(owned.as_ref());
            }
            return;
        }

        // The entity stays live-only: it is written to its chunk's saved data on
        // unload (see `save_entities_by_chunk`), never at spawn, so it can't be both live and
        // serialized at once (which would double it on the next reload).
        gameplay::register_entity(base_entity.entity_id, || entity.rng_owner_base());
        self.entity_tracker.add_entity(&entity, self);

        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.push(entity.clone());
            new_entities
        });
        self.record_tick_spawn(entity.get_entity().entity_id);
        self.add_pending_riders(&entity);
    }

    /// Registers an entity for `get_entity_by_id` only: no tracking, ticking, or persistence.
    #[expect(clippy::needless_pass_by_value)]
    pub fn add_entity_lookup_only(&self, entity: Arc<dyn EntityBase>) {
        self.lookup_only_entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.push(entity.clone());
            new_entities
        });
    }

    /// Undoes `add_entity_lookup_only`: no `SpawnState` or entity tracker involved, since those were never told about it either.
    fn remove_lookup_only_entity(&self, entity: &dyn EntityBase) {
        let base_entity = entity.get_entity();
        base_entity.removed.store(true, Ordering::Release);
        self.lookup_only_entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|e| e.get_entity().entity_uuid != base_entity.entity_uuid);
            new_entities
        });
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase) {
        self.remove_entity_with_reason(entity, RemovalReason::Discarded);
    }

    pub fn remove_entity_with_reason(&self, entity: &dyn EntityBase, reason: RemovalReason) {
        // Entity::remove passes its base projection; retain the registered living owner.
        let registered = self.get_entity_by_id(entity.get_entity().entity_id);
        let entity = registered.as_deref().unwrap_or(entity);
        let base_entity = entity.get_entity();
        if base_entity
            .removal_reason
            .compare_exchange(None, Some(reason))
            .is_err()
        {
            return;
        }
        entity.on_remove(reason);
        base_entity.removed.store(true, Ordering::Release);

        // Vanilla `Entity.setRemoved`: a destroyed entity leaves its vehicle and drops its passengers.
        if let Some(vehicle) = base_entity.get_vehicle() {
            vehicle
                .get_entity()
                .remove_passenger_sync(base_entity.entity_id);
        }
        let passengers = base_entity
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            let passenger_entity = passenger.get_entity();
            base_entity.remove_passenger_sync(passenger_entity.entity_id);
            if passenger.get_living_entity().is_some() && !passenger_entity.is_removed() {
                passenger_entity.dismount_from_removed_vehicle(base_entity.pos.load().y);
            }
        }

        self.entity_tracker.remove_entity(entity, self);
        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|e| e.get_entity().entity_uuid != base_entity.entity_uuid);
            new_entities
        });
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().finish_removal(mob);
        }
        self.lookup_only_entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|e| e.get_entity().entity_uuid != base_entity.entity_uuid);
            new_entities
        });

        for owned in entity.get_owned_entities() {
            self.remove_lookup_only_entity(owned.as_ref());
        }
    }

    /// [`Level::clean_memory`] plus the chunks of live entities that nothing uses any more.
    ///
    /// An entity can walk into a chunk whose entities were never loaded, so no entity chunk
    /// there would ever unload it. Vanilla gives it a section in that chunk, which is saved and
    /// unloaded with the chunk's other sections once the chunk is hidden.
    pub fn clean_memory(&self) -> Vec<Vector2<i32>> {
        let mut chunks = self.level.clean_memory();
        let mut known: FxHashSet<_> = chunks.iter().copied().collect();
        for entity in self.entities.load().iter() {
            let pos = saved_chunk_pos(entity.as_ref());
            if !self.level.is_entity_chunk_in_use(&pos) && known.insert(pos) {
                chunks.push(pos);
            }
        }
        chunks
    }

    pub async fn remove_entities_in_chunks(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        // `clean_entity_chunks` keeps the entity chunks still in use, so their entities have to
        // stay live too. A chunk can also be watched again (a player came back, or it was
        // forced) between the caller finding it unused and this task running.
        let chunks_set: FxHashSet<_> = chunks
            .into_iter()
            .map(|c| *c.borrow())
            .filter(|pos| !self.level.is_entity_chunk_in_use(pos))
            .collect();
        if chunks_set.is_empty() {
            return;
        }
        let mut entities_to_remove = Vec::new();

        self.entities.rcu(|current_entities| {
            entities_to_remove.clear();
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|entity| {
                let pos = saved_chunk_pos(entity.as_ref());
                if chunks_set.contains(&pos) {
                    entities_to_remove.push(entity.clone());
                    false
                } else {
                    true
                }
            });
            new_entities
        });

        self.save_entities_by_chunk(&entities_to_remove, chunks_set.iter().copied())
            .await;

        for entity in entities_to_remove {
            let base = entity.get_entity();
            if base
                .removal_reason
                .compare_exchange(None, Some(RemovalReason::UnloadedToChunk))
                .is_ok()
            {
                base.removed.store(true, Ordering::Release);
            }
            self.entity_tracker.remove_entity(entity.as_ref(), self);
            if let Some(mob) = entity.get_mob() {
                mob.get_mob_entity().finish_removal(mob);
            }
            for owned in entity.get_owned_entities() {
                self.remove_lookup_only_entity(owned.as_ref());
            }
        }

        for chunk_pos in &chunks_set {
            self.save_block_entities(*chunk_pos);
            if let Some((_, entities)) = self.block_entities.remove(chunk_pos) {
                for position in entities.keys() {
                    self.unmodelled_block_entity_nbt.remove(position);
                }
            }
            self.block_entity_tickers.remove_chunk(*chunk_pos);
            self.block_listeners.remove_chunk(chunk_pos);
        }
    }

    pub(crate) fn set_block_breaking(
        &self,
        from: &Entity,
        location: BlockPos,
        progress: BlockBreakingProgress,
    ) {
        let chunk_pos = location.chunk_position(); // pumpkin's BlockPos already has this method
        let (stage, bedrock_event) = match progress {
            BlockBreakingProgress::Start { stage, speed } => (
                stage,
                Some((
                    LevelEvent::BlockStartBreak,
                    bedrock_block_breaking_rate(speed),
                )),
            ),
            BlockBreakingProgress::Update { stage, speed } => (
                stage,
                speed.map(|speed| {
                    (
                        LevelEvent::BlockUpdateBreak,
                        bedrock_block_breaking_rate(speed),
                    )
                }),
            ),
            BlockBreakingProgress::Stop => (-1, Some((LevelEvent::BlockStopBreak, 0))),
        };
        let je_packet = CSetBlockDestroyStage::new(from.entity_id.into(), location, stage as i8);

        if let Some((event_id, data)) = bedrock_event {
            let be_packet = CLevelEvent {
                event_id: VarInt(event_id as i32),
                position: Vector3::new(
                    location.0.x as f32,
                    location.0.y as f32,
                    location.0.z as f32,
                ),
                data: VarInt(data),
            };

            if let Some(player) = self.get_player_by_uuid(from.entity_uuid)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(packet_data) = client.serialize_packet(&be_packet)
            {
                client.try_enqueue_packet(packet_data);
            }

            self.broadcast_to_chunk_except_editioned(
                chunk_pos,
                &[from.entity_uuid],
                &je_packet,
                &be_packet,
            );
        } else {
            self.broadcast_to_chunk_except(chunk_pos, &[from.entity_uuid], &je_packet);
        }
    }

    /// Puts every passenger of `vehicle`, and theirs in turn, onto its vehicle's attachment.
    fn position_passengers(&self, vehicle: &dyn EntityBase) {
        let passengers = vehicle
            .get_entity()
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            crate::entity::position_rider(vehicle, passenger.as_ref());
            if passenger.get_player().is_some()
                && let Some(player) = self.get_player_by_id(passenger.get_entity().entity_id)
            {
                chunker::update_position(&player);
            }
            self.position_passengers(passenger.as_ref());
        }
    }

    pub fn set_block_state(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }
        let replaced_block_state_id = self
            .write_block_state_if(position, block_state_id, |_| true)
            .unwrap_or(Block::AIR.default_state.id);
        self.on_block_state_set(
            position,
            replaced_block_state_id,
            block_state_id,
            flags,
            true,
        )
    }

    /// `set_block_state` without the light update, for callers that change many blocks and
    /// update the light for all of them afterwards with `LightEngine::update_lighting`.
    pub fn set_block_state_without_light(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }
        let replaced_block_state_id = self
            .write_block_state_if(position, block_state_id, |_| true)
            .unwrap_or(Block::AIR.default_state.id);
        self.on_block_state_set(
            position,
            replaced_block_state_id,
            block_state_id,
            flags,
            false,
        )
    }

    /// Vanilla `ServerLevel.isPositionEntityTicking`.
    #[must_use]
    pub fn is_position_entity_ticking(&self, position: &BlockPos) -> bool {
        let chunk = position.chunk_position();
        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active_chunks.entity_ticking.contains(&chunk) && active_chunks.ticking.contains(&chunk)
    }

    /// Vanilla `ServerLevel.updateNeighboursOnBlockSet`: the neighbour updates commands run
    /// themselves after placing blocks with flags that skip them.
    pub fn update_neighbours_on_block_set(
        self: &Arc<Self>,
        position: &BlockPos,
        old_state_id: BlockStateId,
    ) {
        let state_id = self.get_block_state_id(position);
        let old_block = Block::from_state_id(old_state_id);
        let new_block = Block::from_state_id(state_id);
        if old_block != new_block {
            self.block_registry.on_state_replaced(
                self,
                old_block,
                position,
                old_state_id,
                false,
                BlockFlags::empty(),
            );
        }
        self.update_neighbors_at(position, new_block, None);
        if state_id.has_analog_output_signal() {
            self.update_neighbour_for_output_signal(position, new_block);
        }
    }

    /// `set_block_state`, but only when `condition` accepts the current state. The check and
    /// the write are atomic, so a block another task placed in between is never overwritten.
    /// Returns the replaced state, or `None` when nothing was written.
    pub fn set_block_state_if(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        condition: impl Fn(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }
        let replaced_block_state_id =
            self.write_block_state_if(position, block_state_id, condition)?;
        Some(self.on_block_state_set(
            position,
            replaced_block_state_id,
            block_state_id,
            flags,
            true,
        ))
    }

    /// Writes the state into the loaded chunk
    fn write_block_state_if(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
        condition: impl Fn(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let replaced_block_state_id = chunk.set_block_absolute_y_if(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                    block_state_id,
                    &condition,
                )?;
                // Mark chunk dirty if it isn't already
                if replaced_block_state_id != block_state_id && !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
                Some(replaced_block_state_id)
            })
            .flatten()
    }

    /// Everything `set_block_state` does after the chunk write: callbacks, neighbour updates,
    /// client sync, POI and lighting.
    fn update_poi(
        &self,
        position: &BlockPos,
        old_state_id: BlockStateId,
        new_state_id: BlockStateId,
    ) {
        let old = PoiType::from_state_id(old_state_id.as_u16());
        let new = PoiType::from_state_id(new_state_id.as_u16());
        if old == new {
            return;
        }
        let mut poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if old.is_some() {
            poi.remove(position);
        }
        if let Some(poi_type) = new {
            poi.add_poi(*position, poi_type);
        }
    }

    /// [`Self::update_poi`] for writes that only know the new state: the old type comes from
    /// the POI storage.
    fn update_pois_from_stored(&self, changes: &[(BlockPos, BlockStateId)]) {
        let mut poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (position, state_id) in changes {
            let new = PoiType::from_state_id(state_id.as_u16());
            let old = poi.get_type(position);
            if old == new {
                continue;
            }
            if old.is_some() {
                poi.remove(position);
            }
            if let Some(poi_type) = new {
                poi.add_poi(*position, poi_type);
            }
        }
    }

    /// Everything `set_block_state` does after the chunk write: callbacks, neighbour updates,
    /// client sync, POI and lighting (when `update_light` is set).
    #[expect(
        clippy::too_many_lines,
        reason = "one step per part of vanilla `setBlock`"
    )]
    fn on_block_state_set(
        self: &Arc<Self>,
        position: &BlockPos,
        replaced_block_state_id: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        update_light: bool,
    ) -> BlockStateId {
        if !flags.contains(BlockFlags::FORCE_STATE) && replaced_block_state_id == block_state_id {
            return block_state_id;
        }

        let old_block = Block::from_state_id(replaced_block_state_id);
        let new_block = Block::from_state_id(block_state_id);
        let is_new_block = old_block != new_block;
        let block_moved = flags.contains(BlockFlags::MOVED);

        if is_new_block
            && block_entity_name(old_block).is_some()
            && block_entity_name(old_block) != block_entity_name(new_block)
        {
            if let Some(entity) = self.get_block_entity(position)
                && !flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK)
            {
                entity.on_block_replaced(self, position);
            }
            self.remove_block_entity(position);
        }

        if is_new_block && (flags.contains(BlockFlags::NOTIFY_NEIGHBORS) || block_moved) {
            self.block_registry.on_state_replaced(
                self,
                old_block,
                position,
                replaced_block_state_id,
                block_moved,
                flags,
            );
        }

        if !flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK) {
            if is_new_block {
                self.on_block_placed(
                    position,
                    new_block,
                    block_state_id,
                    replaced_block_state_id,
                    block_moved,
                );
            } else if new_block == &Block::WATER || new_block == &Block::LAVA {
                // Vanilla runs `onPlace` on every state change. `LiquidBlock.onPlace` schedules
                // the fluid tick there, before the neighbour updates schedule theirs, and fluid
                // that changes level relies on that order.
                self.block_registry.on_placed_fluid(
                    self,
                    self.get_fluid(position),
                    block_state_id,
                    position,
                    replaced_block_state_id,
                    block_moved,
                );
            }
        } else if is_new_block
            && new_block.default_state.block_entity_type != u16::MAX
            && self.get_block_entity(position).is_none()
            && let Some(entity) =
                crate::block::entities::create_block_entity_for_state(block_state_id, *position)
        {
            // `LevelChunk.setBlockState` creates the block entity even when `onPlace` is skipped.
            self.add_block_entity(entity);
        }

        // Level.java setBlock
        if self.get_block_state_id(position) == block_state_id {
            if flags.contains(BlockFlags::NOTIFY_LISTENERS) {
                self.send_block_updated(position, replaced_block_state_id, block_state_id);
            }

            if flags.contains(BlockFlags::NOTIFY_NEIGHBORS) {
                self.update_neighbors_at(position, old_block, None);
                if block_state_id.has_analog_output_signal() {
                    self.update_neighbour_for_output_signal(position, new_block);
                }
            }

            if !flags.contains(BlockFlags::UPDATE_KNOWN_SHAPE) {
                let mut neighbour_update_flags = flags;
                neighbour_update_flags.remove(BlockFlags::NOTIFY_NEIGHBORS);
                neighbour_update_flags.remove(BlockFlags::SKIP_DROPS);
                self.block_registry.prepare(
                    self,
                    position,
                    old_block,
                    replaced_block_state_id,
                    neighbour_update_flags,
                );
                self.block_registry.update_neighbors(
                    self,
                    position,
                    block_state_id,
                    neighbour_update_flags,
                );
                self.block_registry.prepare(
                    self,
                    position,
                    new_block,
                    block_state_id,
                    neighbour_update_flags,
                );
            }

            self.update_poi(position, replaced_block_state_id, block_state_id);
        }

        let old_state = replaced_block_state_id.to_state();
        let new_state = block_state_id.to_state();
        if update_light
            && pumpkin_world::lighting::LightEngine::has_different_light_properties(
                old_state, new_state,
            )
        {
            self.level.light_engine.check_block(*position);
        }

        replaced_block_state_id
    }

    /// Runs the placed callbacks for a block and its fluid, like vanilla `BlockState.onPlace`.
    pub(crate) fn on_block_placed(
        self: &Arc<Self>,
        position: &BlockPos,
        new_block: &Block,
        block_state_id: BlockStateId,
        replaced_block_state_id: BlockStateId,
        moved: bool,
    ) {
        self.block_registry.on_placed(
            self,
            new_block,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
        let new_fluid = self.get_fluid(position);
        self.block_registry.on_placed_fluid(
            self,
            new_fluid,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
    }

    /// Vanilla `Level.removeBlock`: leaves the block's water or air behind and updates
    /// neighbours and clients, without drops or break particles.
    pub fn remove_block(self: &Arc<Self>, position: &BlockPos) {
        let state_id = if *self.get_fluid(position) == Fluid::WATER {
            Block::WATER.default_state.id
        } else {
            Block::AIR.default_state.id
        };
        self.set_block_state(position, state_id, BlockFlags::NOTIFY_ALL);
    }

    pub fn break_block(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        if let Some(player) = cause
            && self.is_in_spawn_protection(player, position)
        {
            player.send_system_message(&TextComponent::translate_cross(
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                [TextComponent::text(player.gameprofile.name.clone())],
            ));
            return None;
        }

        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air() {
            return None;
        }

        if let Some(player) = cause {
            // Vanilla `Block.playerWillDestroy`.
            if broken_block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_GUARDED_BY_PIGLINS) {
                crate::entity::mob::piglin_ai::PiglinAi::anger_nearby_piglins(self, player, false);
            }
        }
        // Vanilla `playerDestroy` gets the block entity the block had before it was removed.
        let destroyed_hive =
            crate::block::blocks::beehive::BeehiveBlock::destroyed_hive(self, position, cause);

        let mut flags = flags;
        let mut event = BlockBreakEvent::new(
            cause.cloned(),
            broken_block,
            *position,
            0,
            !flags.contains(BlockFlags::SKIP_DROPS),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return None;
        }

        if event.drop {
            flags.remove(BlockFlags::SKIP_DROPS);
        } else {
            flags.insert(BlockFlags::SKIP_DROPS);
        }

        if let Some(player) = cause {
            crate::block::entities::shulker_box::player_will_destroy(self, position, player);
        }
        if let Some(player) = cause
            && broken_block == &Block::CREAKING_HEART
        {
            crate::block::blocks::creaking_heart::CreakingHeartBlock::player_will_destroy(
                self, position, player,
            );
        }
        let broken_block_state =
            crate::block::blocks::decorated_pot::DecoratedPotBlock::player_will_destroy(
                self,
                position,
                broken_block,
                broken_block_state,
                cause,
            );

        if !flags.contains(BlockFlags::SKIP_DROPS) {
            let tool = cause.as_ref().and_then(|p| {
                let item = p.inventory().held_item();
                if item.is_empty() { None } else { Some(item) }
            });
            let params = crate::world::loot::LootContextParameters {
                world: Some(self),
                tool,
                block_state: Some(broken_block_state),
                position: Some(position.to_f64()),
                killed_by_player: Some(cause.is_some()),
                ..Default::default()
            };
            crate::block::drop_loot(self, broken_block, position, true, &params);
        }

        let new_state_id = if *self.get_fluid(position) == Fluid::WATER {
            Block::WATER.default_state.id
        } else {
            Block::AIR.default_state.id
        };

        let broken_state_id = self.set_block_state(position, new_state_id, flags);
        if let (Some(player), Some(hive)) = (cause, destroyed_hive) {
            crate::block::blocks::beehive::BeehiveBlock::player_destroy(
                self,
                player,
                position,
                broken_state_id,
                &hive,
            );
        }
        self.broadcast_destroy_block_particles(position, broken_state_id, new_state_id, cause);

        Some(broken_state_id)
    }

    fn broadcast_destroy_block_particles(
        &self,
        position: &BlockPos,
        broken_state_id: BlockStateId,
        new_state_id: BlockStateId,
        cause: Option<&Arc<Player>>,
    ) {
        let broken_block = Block::from_state_id(broken_state_id);
        if !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let je_packet = CWorldEvent::new(
                WorldEvent::ParticlesDestroyBlock as i32,
                *position,
                broken_state_id.as_u16().into(),
                false,
            );
            let be_packet = CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(broken_state_id) as i32),
            };
            let chunk_pos = position.chunk_position();
            if let Some(player) = cause {
                // Java predicts its own break effect; Bedrock needs the server event.
                if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                    client.try_enqueue_client_packet(&be_packet);
                }
                self.broadcast_to_chunk_except_editioned(
                    chunk_pos,
                    &[player.get_entity().entity_uuid],
                    &je_packet,
                    &be_packet,
                );
            } else {
                self.broadcast_to_chunk_editioned(chunk_pos, &je_packet, &be_packet);
            }
        }
    }

    /// Vanilla `Level.destroyBlock`: [`Self::break_block`] without a player, followed by a
    /// `block_destroy` game event from `breaker`.
    pub fn destroy_block(
        self: &Arc<Self>,
        position: &BlockPos,
        breaker: Option<&dyn EntityBase>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        let broken = self.break_block(position, None, flags)?;
        self.emit_game_event_with_context(
            pumpkin_data::game_event::GameEvent::BlockDestroy.name(),
            position.to_centered_f64(),
            &game_event::GameEventContext {
                source_entity: breaker,
                affected_state: Some(broken),
            },
        );
        Some(broken)
    }

    #[must_use]
    pub fn get_block_drops(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        entity: Option<&dyn EntityBase>,
    ) -> Vec<ItemStack> {
        let (block, state) = self.get_block_and_state(position);
        if state.is_air() {
            return Vec::new();
        }
        if state.tool_required()
            && !tool
                .as_ref()
                .is_some_and(|stack| stack.is_correct_for_drops(block))
        {
            return Vec::new();
        }
        let Some(loot_table) = block.loot_table.and_then(|key| self.get_loot_table(key)) else {
            return Vec::new();
        };
        let seed: i64 = rand::random();
        let block_entity = self.get_block_entity(position);
        let params = crate::world::loot::LootContextParameters {
            world: Some(self),
            tool: Some(tool.unwrap_or_else(|| ItemStack::EMPTY.clone())),
            block_state: Some(state),
            block_entity: block_entity.as_deref(),
            position: Some(position.to_f64()),
            this_entity: entity,
            ..Default::default()
        };
        crate::world::loot::generate_loot_from_handle(&loot_table, seed, &params)
    }

    pub fn break_block_naturally(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        trigger_effect: bool,
        mut flags: BlockFlags,
    ) -> bool {
        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air() {
            return false;
        }

        let can_harvest = !broken_block_state.tool_required()
            || tool
                .as_ref()
                .is_none_or(|stack| stack.is_correct_for_drops(broken_block));

        if !flags.contains(BlockFlags::SKIP_DROPS) && can_harvest {
            let params = crate::world::loot::LootContextParameters {
                world: Some(self),
                tool: tool.filter(|item| !item.is_empty()),
                block_state: Some(broken_block_state),
                position: Some(position.to_f64()),
                ..Default::default()
            };
            crate::block::drop_loot(self, broken_block, position, true, &params);
        }

        flags.insert(BlockFlags::SKIP_DROPS);
        let new_state_id = if *self.get_fluid(position) == Fluid::WATER {
            Block::WATER.default_state.id
        } else {
            Block::AIR.default_state.id
        };

        let broken_state_id = self.set_block_state(position, new_state_id, flags);
        let broken_block = Block::from_state_id(broken_state_id);
        if trigger_effect
            && !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let je_packet = CWorldEvent::new(
                WorldEvent::ParticlesDestroyBlock as i32,
                *position,
                broken_state_id.as_u16().into(),
                false,
            );
            let be_packet = CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(broken_state_id) as i32),
            };
            self.broadcast_to_chunk_editioned(position.chunk_position(), &je_packet, &be_packet);
        }

        broken_state_id != new_state_id || !broken_block.is_air()
    }

    #[must_use]
    pub const fn environment_attributes(&self) -> EnvironmentAttributes<'_> {
        EnvironmentAttributes::new(self)
    }

    #[must_use]
    pub fn get_sky_darken(&self) -> i32 {
        let sky_light_level = self.environment_attributes().get_dimension_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySkyLightLevel,
        );
        (15.0 - sky_light_level).clamp(0.0, 15.0) as i32
    }

    #[must_use]
    pub fn is_bright_outside(&self) -> bool {
        !self.dimension.has_fixed_time && self.get_sky_darken() < 4
    }

    #[must_use]
    pub fn is_dark_outside(&self) -> bool {
        !self.dimension.has_fixed_time && !self.is_bright_outside()
    }

    /// Checks if daylight burns undead monsters (`EnvironmentAttributes.MONSTERS_BURN`).
    #[must_use]
    pub fn monsters_burn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayMonstersBurn,
            pos,
        )
    }

    /// Checks if bees should stay inside beehives/nests (`EnvironmentAttributes.BEES_STAY_IN_HIVE`).
    #[must_use]
    pub fn bees_stay_in_hive(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayBeesStayInHive,
            pos,
        )
    }

    /// Checks if a creaking heart is active (`EnvironmentAttributes.CREAKING_ACTIVE`).
    #[must_use]
    pub fn creaking_active(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCreakingActive,
            pos,
        )
    }

    /// Checks if an eyeblossom flower should be open (`EnvironmentAttributes.EYEBLOSSOM_OPEN`).
    #[must_use]
    pub fn eyeblossom_open(&self, pos: &BlockPos) -> Option<bool> {
        self.environment_attributes().get_value_tri_state(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayEyeblossomOpen,
            pos,
        )
    }

    #[must_use]
    pub fn get_effective_sky_brightness(&self, pos: &BlockPos) -> i32 {
        self.effective_sky_brightness_from(self.get_sky_light_level(pos))
    }

    fn effective_sky_brightness_from(&self, sky_light: u8) -> i32 {
        i32::from(sky_light) - self.get_sky_darken()
    }

    #[must_use]
    pub fn get_sun_angle(&self, pos: &BlockPos) -> f32 {
        let sun_angle_deg = self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::VisualSunAngle,
            pos,
        );
        sun_angle_deg * (std::f32::consts::PI / 180.0)
    }

    #[must_use]
    pub fn get_moon_phase(&self) -> MoonPhase {
        self.environment_attributes()
            .get_dimension_value_moon_phase()
    }

    #[must_use]
    pub fn get_moon_brightness(&self, pos: &BlockPos) -> f32 {
        let moon_phase = self.environment_attributes().get_value_moon_phase(pos);
        MOON_BRIGHTNESS_PER_PHASE[usize::from(moon_phase.index())]
    }

    #[must_use]
    pub fn can_pillager_patrol_spawn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCanPillagerPatrolSpawn,
            pos,
        )
    }

    /// The `gameplay/snow_golem_melts` attribute.
    #[must_use]
    pub fn snow_golem_melts(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySnowGolemMelts,
            pos,
        )
    }

    #[must_use]
    pub fn surface_slime_spawn_chance(&self, pos: &BlockPos) -> f32 {
        self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySurfaceSlimeSpawnChance,
            pos,
        )
    }

    #[must_use]
    pub fn villager_activity(&self, pos: &BlockPos, baby: bool) -> Activity {
        self.environment_attributes().get_value_activity(baby, pos)
    }

    /// Vanilla `StructureManager.getStructureWithPieceAt(pos, tag).isValid()`.
    #[must_use]
    pub fn is_in_structure_piece(
        &self,
        pos: &BlockPos,
        structures: &pumpkin_data::tag::Tag,
    ) -> bool {
        self.level
            .is_inside_structure_piece(pos, |structure| structures.0.contains(&structure.to_name()))
    }

    pub fn get_raw_brightness(&self, pos: &BlockPos, sky_darken: u8) -> u8 {
        let sky_light = self.get_sky_light_level(pos).saturating_sub(sky_darken);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        sky_light.max(block_light)
    }

    pub fn get_max_local_raw_brightness(&self, pos: &BlockPos) -> u8 {
        self.get_raw_brightness(pos, self.get_sky_darken() as u8)
    }

    /// local brightness through the dimension curve.
    #[must_use]
    pub fn get_light_level_dependent_magic_value(&self, pos: &BlockPos) -> f32 {
        self.light_level_dependent_magic_value_with_sky(pos, self.get_sky_light_level(pos))
    }

    /// Vanilla `LevelReader.getPathfindingCostFromLightLevels`.
    #[must_use]
    pub fn get_pathfinding_cost_from_light_levels(&self, pos: &BlockPos) -> f32 {
        self.get_light_level_dependent_magic_value(pos) - 0.5
    }

    /// [`Self::get_light_level_dependent_magic_value`] for a sky light the caller already read.
    #[must_use]
    pub fn light_level_dependent_magic_value_with_sky(&self, pos: &BlockPos, sky_light: u8) -> f32 {
        let sky_light = sky_light.saturating_sub(self.get_sky_darken() as u8);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        brightness::light_level_curve(sky_light.max(block_light), self.dimension.ambient_light)
    }

    pub fn get_block_light_level(&self, position: &BlockPos) -> Option<u8> {
        self.level
            .light_engine
            .get_block_light_level(&self.level, position)
    }

    pub fn get_sky_light_level(&self, position: &BlockPos) -> u8 {
        self.level
            .light_engine
            .get_sky_light_level(&self.level, position)
    }

    #[must_use]
    pub fn can_see_sky(&self, position: &BlockPos) -> bool {
        self.is_within_build_height(position)
            && self.get_sky_light_level(position) >= MAX_LIGHT_LEVEL
    }

    /// Vanilla `LevelReader.canSeeSkyFromBelowWater`: below sea level, liquid and blocks that let
    /// light through don't hide the sky.
    #[must_use]
    pub fn can_see_sky_from_below_water(&self, position: &BlockPos) -> bool {
        if position.0.y >= self.sea_level {
            return self.can_see_sky(position);
        }
        let (x, z) = (position.0.x, position.0.z);
        self.can_see_sky(&BlockPos::new(x, self.sea_level, z))
            && (position.0.y + 1..self.sea_level).all(|y| {
                let state = self.get_block_state(&BlockPos::new(x, y, z));
                state.opacity == 0 || state.is_liquid()
            })
    }

    /// [`Self::can_see_sky`] for a sky light the caller already read.
    #[must_use]
    pub const fn can_see_sky_with_light(&self, position: &BlockPos, sky_light: u8) -> bool {
        self.is_within_build_height(position) && sky_light >= MAX_LIGHT_LEVEL
    }

    const fn is_within_build_height(&self, position: &BlockPos) -> bool {
        position.0.y >= self.dimension.min_y
            && position.0.y < self.dimension.min_y + self.dimension.height
    }

    pub fn set_block_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_block_light_level(&self.level, position, light_level);
    }

    pub fn set_sky_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_sky_light_level(&self.level, position, light_level);
    }

    pub fn get_biome(&self, position: &BlockPos) -> &'static Biome {
        let chunk_pos = position.chunk_position();
        if let Some(chunk) = self.level.loaded_chunks.get(&chunk_pos) {
            let id = chunk
                .section
                .get_rough_biome_absolute_y(
                    (position.0.x & 15) as usize,
                    position.0.y,
                    (position.0.z & 15) as usize,
                )
                .unwrap_or(0);
            Biome::from_id(id).unwrap_or(&Biome::PLAINS)
        } else {
            &Biome::PLAINS
        }
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u32,
        priority: TickPriority,
    ) {
        self.level
            .schedule_block_tick(block, block_pos, delay, priority);
    }

    pub fn schedule_block_tick_with_order(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u32,
        priority: TickPriority,
        tick_order: u64,
    ) {
        self.level
            .schedule_block_tick_with_order(block, block_pos, delay, priority, tick_order);
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &Fluid,
        block_pos: BlockPos,
        delay: u32,
        priority: TickPriority,
    ) {
        self.level
            .schedule_fluid_tick(fluid, block_pos, delay, priority);
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.level.is_block_tick_scheduled(block_pos, block)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.level.is_fluid_tick_scheduled(block_pos, fluid)
    }

    /// Close container screens for all players who have a container open at the given block position.
    pub fn close_container_screens_at(&self, position: &BlockPos) {
        let players = self.players.load();
        for player in players.iter() {
            if player.open_container_pos.load() == Some(*position) {
                player.close_handled_screen();
            }
        }
    }

    /// Fires `ItemSpawnEvent` for an item entity about to spawn, false if a plugin cancelled it.
    pub fn fire_item_spawn_event(&self, entity: &Entity, stack: &ItemStack) -> bool {
        let mut item_event = crate::plugin::api::events::entity::item_spawn::ItemSpawnEvent::new(
            entity.entity_id,
            entity.pos.load(),
            stack.item.registry_key.to_string(),
        );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut item_event);
        }
        !item_event.cancelled
    }

    pub fn drop_stack(self: &Arc<Self>, pos: &BlockPos, stack: ItemStack) {
        if stack.is_empty() {
            return;
        }

        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;
        // Vanilla `Block.popResource`.
        let r = gameplay::game_random();
        let spawn_pos = Vector3::new(
            f64::from(pos.0.x) + 0.5 + r.next_inbetween_f64(-0.25, 0.25),
            f64::from(pos.0.y) + 0.5 + r.next_inbetween_f64(-0.25, 0.25) - half_height,
            f64::from(pos.0.z) + 0.5 + r.next_inbetween_f64(-0.25, 0.25),
        );

        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&entity, &stack) {
            return;
        }

        let item_entity = Arc::new(ItemEntity::new(entity, stack));
        item_entity.set_default_pickup_delay();
        self.spawn_entity(item_entity);
    }

    pub fn drop_stack_from_face(
        self: &Arc<Self>,
        pos: &BlockPos,
        face: BlockDirection,
        stack: ItemStack,
    ) {
        if stack.is_empty() {
            return;
        }

        let offset = face.to_offset();
        let step_x = offset.x;
        let step_y = offset.y;
        let step_z = offset.z;

        let half_width = f64::from(EntityType::ITEM.dimension[0]) / 2.0;
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;

        let (spawn_pos, velocity) = {
            let r = gameplay::game_random();
            let x = f64::from(pos.0.x)
                + 0.5
                + if step_x == 0 {
                    r.next_inbetween_f64(-0.25, 0.25)
                } else {
                    f64::from(step_x) * (0.5 + half_width)
                };
            let y = f64::from(pos.0.y)
                + 0.5
                + if step_y == 0 {
                    r.next_inbetween_f64(-0.25, 0.25)
                } else {
                    f64::from(step_y) * (0.5 + half_height)
                }
                - half_height;
            let z = f64::from(pos.0.z)
                + 0.5
                + if step_z == 0 {
                    r.next_inbetween_f64(-0.25, 0.25)
                } else {
                    f64::from(step_z) * (0.5 + half_width)
                };

            let delta_x = if step_x == 0 {
                r.next_inbetween_f64(-0.1, 0.1)
            } else {
                f64::from(step_x) * 0.1
            };
            let delta_y = if step_y == 0 {
                r.next_inbetween_f64(0.0, 0.1)
            } else {
                f64::from(step_y) * 0.1 + 0.1
            };
            let delta_z = if step_z == 0 {
                r.next_inbetween_f64(-0.1, 0.1)
            } else {
                f64::from(step_z) * 0.1
            };

            (
                Vector3::new(x, y, z),
                Vector3::new(delta_x, delta_y, delta_z),
            )
        };

        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&entity, &stack) {
            return;
        }

        let item_entity = Arc::new(ItemEntity::new_with_velocity(
            entity,
            stack,
            velocity,
            ItemEntity::DEFAULT_PICKUP_DELAY,
        ));
        self.spawn_entity(item_entity);
    }

    pub fn strike_lightning(self: &Arc<Self>, pos: Vector3<f64>, effect_only: bool) {
        use pumpkin_data::entity::EntityType;
        use uuid::Uuid;
        let server_ref = self.server.upgrade();
        if let Some(server_ref) = server_ref {
            let mut event =
                crate::plugin::api::events::world::lightning_strike::LightningStrikeEvent::new(
                    pos,
                    effect_only,
                );
            server_ref
                .plugin_manager
                .fire_blocking(&server_ref, &mut event);
            if event.cancelled {
                return;
            }
        }

        let lightning = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos,
            self,
            Uuid::new_v4(),
        );

        if let Some(bolt) = lightning
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            bolt.set_visual_only(effect_only);
        }

        self.spawn_entity(lightning);
    }

    /* ItemScatterer.java */
    pub fn scatter_inventory(
        self: &Arc<Self>,
        position: &BlockPos,
        inventory: &Arc<dyn Inventory>,
    ) {
        for i in 0..inventory.size() {
            self.scatter_stack(
                f64::from(position.0.x),
                f64::from(position.0.y),
                f64::from(position.0.z),
                inventory.remove_stack(i),
            );
        }
    }
    pub fn scatter_stack(self: &Arc<Self>, x: f64, y: f64, z: f64, mut stack: ItemStack) {
        const TRIANGULAR_DEVIATION: f64 = 0.114_850_001_711_398_36;

        const XZ_MODE: f64 = 0.0;
        const Y_MODE: f64 = 0.2;

        let width = f64::from(EntityType::ITEM.dimension[0]);
        let half_width = width / 2.0;
        let spawn_area = 1.0 - width;

        let rng = game_random();

        // TODO: Use world random here: world.random.nextDouble()
        let x = rng.next_f64().mul_add(spawn_area, x.floor()) + half_width;
        let y = rng.next_f64().mul_add(spawn_area, y.floor());
        let z = rng.next_f64().mul_add(spawn_area, z.floor()) + half_width;

        while !stack.is_empty() {
            let item = stack.split((rng.next_bounded_i32(21) + 10) as u8);
            let velocity = Vector3::new(
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(Y_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
            );

            let entity = Entity::new(self.clone(), Vector3::new(x, y, z), &EntityType::ITEM);
            let entity = Arc::new(ItemEntity::new_with_velocity(entity, item, velocity, 0));
            self.spawn_entity(entity);
        }
    }
    /* End ItemScatterer.java */

    /// Vanilla `Level.hasChunksAt` for a block area.
    #[must_use]
    pub fn has_chunks_at(&self, min_x: i32, min_z: i32, max_x: i32, max_z: i32) -> bool {
        (min_x >> 4..=max_x >> 4).all(|chunk_x| {
            (min_z >> 4..=max_z >> 4)
                .all(|chunk_z| self.level.is_chunk_loaded(&Vector2::new(chunk_x, chunk_z)))
        })
    }

    pub fn sync_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        let chunk_pos = position.chunk_position();
        self.broadcast_to_chunk(
            chunk_pos,
            &CWorldEvent::new(world_event as i32, position, data, false),
        );
    }

    /// Vanilla `ServerLevel.globalLevelEvent`: every player on the server hears it, from at most
    /// 32 blocks away in this level and at their own position in the others.
    pub fn sync_global_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        if !self.level_info.load().game_rules.global_sound_events {
            self.sync_world_event(world_event, position, data);
            return;
        }
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let center = position.to_centered_f64();
        for player in server.get_all_players() {
            let player_pos = player.position();
            let sound_pos = if std::ptr::eq(player.world().as_ref(), self) {
                if player_pos.squared_distance_to_vec(&center) < 32.0 * 32.0 {
                    center
                } else {
                    player_pos + (center - player_pos).normalize() * 32.0
                }
            } else {
                player_pos
            };
            player.try_send_client_packet(&CWorldEvent::new(
                world_event as i32,
                BlockPos::floored_v(sound_pos),
                data,
                true,
            ));
        }
    }

    pub fn set_block_destroy_stage(&self, entity_id: i32, location: BlockPos, stage: i8) {
        let chunk_pos = location.chunk_position();
        let packet = CSetBlockDestroyStage::new(entity_id.into(), location, stage);
        self.broadcast_to_chunk(chunk_pos, &packet);
    }
    #[must_use]
    pub fn is_valid(dest: BlockPos) -> bool {
        Self::is_valid_horizontally(dest) && Self::is_valid_vertically(dest.0.y)
    }
    #[must_use]
    pub fn is_valid_horizontally(dest: BlockPos) -> bool {
        // Note: 30_000_000 is not valid, but -30_000_000 is.
        (-30_000_000..30_000_000).contains(&dest.0.x)
            && (-30_000_000..30_000_000).contains(&dest.0.z)
    }
    #[must_use]
    pub fn is_valid_vertically(y: i32) -> bool {
        // Note: 20_000_000 is not valid, but -20_000_000 is.
        (-20_000_000..20_000_000).contains(&y)
    }
    #[must_use]
    pub fn is_in_build_limit(&self, dest: BlockPos) -> bool {
        self.is_in_height_limit(dest.0.y) && Self::is_valid_horizontally(dest)
    }
    #[must_use]
    pub fn is_in_height_limit(&self, y: i32) -> bool {
        (self.get_bottom_y()..=self.get_top_y()).contains(&y)
    }
    pub const fn get_bottom_y(&self) -> i32 {
        self.dimension.min_y
    }
    pub const fn get_top_y(&self) -> i32 {
        self.dimension.min_y + self.dimension.height - 1
    }
    /// Gets a `Block` from the block registry. Returns `Block::AIR` if the block was not found.
    pub fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }

    /// Whether [`Self::get_block`] can return `block` anywhere in the box from `min` to `max`.
    /// Answers from the section palettes, so it may say yes when no block matches.
    #[must_use]
    pub fn may_get_block_in(&self, min: BlockPos, max: BlockPos, block: &Block) -> bool {
        // Unloaded chunks and positions outside the build limit read as air.
        if block.id == Block::AIR.id {
            return true;
        }
        let min_section_y = get_section_cord(min.0.y.max(self.get_bottom_y()));
        let max_section_y = get_section_cord(max.0.y.min(self.get_top_y()));
        (get_section_cord(min.0.x)..=get_section_cord(max.0.x)).any(|chunk_x| {
            (get_section_cord(min.0.z)..=get_section_cord(max.0.z)).any(|chunk_z| {
                self.level
                    .read_chunk_sync(&Vector2::new(chunk_x, chunk_z), |chunk| {
                        let sections = chunk
                            .section
                            .block_sections
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let bottom = get_section_cord(chunk.section.min_y);
                        (min_section_y..=max_section_y).any(|section_y| {
                            usize::try_from(section_y - bottom)
                                .ok()
                                .and_then(|index| sections.get(index))
                                .is_some_and(|palette| {
                                    palette.contains_matching(|state| {
                                        Block::from_state_id(state).id == block.id
                                    })
                                })
                        })
                    })
                    .unwrap_or(false)
            })
        })
    }

    #[must_use]
    pub fn get_block_state_id_if_loaded(&self, position: &BlockPos) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk
                .section
                .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
        })?
    }

    #[must_use]
    pub fn get_block_state_if_loaded(&self, position: &BlockPos) -> Option<&'static BlockState> {
        self.get_block_state_id_if_loaded(position)
            .map(BlockState::from_id)
    }

    #[must_use]
    pub fn is_loaded(&self, position: &BlockPos) -> bool {
        self.get_block_state_id_if_loaded(position).is_some()
    }

    pub(crate) fn get_fluid_from_state_id(id: BlockStateId) -> &'static pumpkin_data::fluid::Fluid {
        Self::get_fluid_type_from_state_id(id).to_flowing()
    }

    /// Vanilla `FluidState.getType`: unlike [`Self::get_fluid_from_state_id`], a source is
    /// `WATER` or `LAVA`. Scheduled fluid ticks are keyed and run by this exact type.
    pub(crate) const fn get_fluid_type_from_state_id(
        id: BlockStateId,
    ) -> &'static pumpkin_data::fluid::Fluid {
        if let Some(fluid) = Fluid::from_state_id(id) {
            return fluid;
        }
        // These blocks contain source water without a `waterlogged` property.
        if matches!(
            id.to_block_id(),
            pumpkin_data::BlockId::KELP
                | pumpkin_data::BlockId::KELP_PLANT
                | pumpkin_data::BlockId::SEAGRASS
                | pumpkin_data::BlockId::TALL_SEAGRASS
                | pumpkin_data::BlockId::BUBBLE_COLUMN
        ) || id.is_waterlogged()
        {
            &Fluid::WATER
        } else {
            &Fluid::EMPTY
        }
    }

    pub(crate) fn fluid_state_from_block_state(id: BlockStateId) -> (&'static Fluid, FluidState) {
        let fluid = Self::get_fluid_from_state_id(id);
        let source = if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            &Fluid::EMPTY
        };
        let mut state = source.states[source.default_state_index as usize].clone();

        if matches!(
            id.to_block_id(),
            pumpkin_data::BlockId::WATER | pumpkin_data::BlockId::LAVA
        ) {
            // LiquidBlock#getFluidState: source, amounts 7..1, then falling amount 8.
            // The fluid family's first state is not the state of the actual block.
            let level =
                pumpkin_data::block_properties::WaterLikeProperties::from_state_id(id).level;
            let amount = if level == 0 || level >= 8 {
                8
            } else {
                8 - level
            };
            state.height = f32::from(amount) / 9.0;
            state.level = i16::from(amount);
            state.is_source = level == 0;
            state.is_still = state.is_source;
            state.falling = level >= 8;
            state.block_state_id = pumpkin_data::block_properties::WaterLikeProperties {
                level: level.min(8),
            }
            .to_state_id(id.to_block());
        }

        // Keep the normalized family used by fluid callbacks, independently of source state.
        (fluid, state)
    }

    pub fn get_fluid(&self, position: &BlockPos) -> &'static pumpkin_data::fluid::Fluid {
        let id = self.get_block_state_id(position);
        Self::get_fluid_from_state_id(id)
    }

    pub fn get_block_and_fluid(
        &self,
        position: &BlockPos,
    ) -> (
        &'static pumpkin_data::Block,
        &'static pumpkin_data::fluid::Fluid,
    ) {
        let id = self.get_block_state_id(position);
        (id.to_block(), Self::get_fluid_from_state_id(id))
    }

    pub fn get_fluid_and_fluid_state(&self, position: &BlockPos) -> (&'static Fluid, FluidState) {
        let id = self.get_block_state_id(position);
        Self::fluid_state_from_block_state(id)
    }

    /// Vanilla `getFluidState(pos).is(Fluids.WATER)`: source water, also inside water plants
    /// and waterlogged blocks.
    pub fn is_water_source(&self, position: &BlockPos) -> bool {
        let (fluid, state) = self.get_fluid_and_fluid_state(position);
        fluid.matches_type(&Fluid::WATER) && state.is_source
    }

    /// Whether the fluid at `position` is in `tag`, with a source counting as the still fluid.
    pub fn fluid_state_has_tag(
        &self,
        position: &BlockPos,
        tag: &'static pumpkin_data::tag::Tag,
    ) -> bool {
        use pumpkin_data::tag::Taggable;
        let (fluid, state) = self.get_fluid_and_fluid_state(position);
        let fluid = if !state.is_source {
            fluid
        } else if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            fluid
        };
        fluid.has_tag(tag)
    }

    /// `FluidState#getHeight` includes the full block when the same fluid is above.
    /// Keep `state.height` as the own height used by flow-velocity calculations.
    pub fn get_fluid_height(&self, position: &BlockPos, fluid: &Fluid, state: &FluidState) -> f32 {
        if state.is_empty {
            0.0
        } else if fluid.matches_type(self.get_fluid(&position.up())) {
            1.0
        } else {
            state.height
        }
    }

    pub fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// [`Self::get_block_state_id`] of every position in the box, in [`BlockPos::iterate`]
    /// order. Each chunk is looked up and locked once instead of once per block, which matters
    /// when entities in parallel islands read the same chunk.
    #[must_use]
    pub fn get_block_state_ids_in(&self, a: BlockPos, b: BlockPos) -> Vec<BlockStateId> {
        let min = Vector3::new(a.0.x.min(b.0.x), a.0.y.min(b.0.y), a.0.z.min(b.0.z));
        let max = Vector3::new(a.0.x.max(b.0.x), a.0.y.max(b.0.y), a.0.z.max(b.0.z));
        if !Self::is_valid_horizontally(BlockPos(min))
            || !Self::is_valid_horizontally(BlockPos(max))
        {
            return BlockPos::iterate(a, b)
                .map(|pos| self.get_block_state_id(&pos))
                .collect();
        }
        let size_x = (max.x - min.x + 1) as usize;
        let size_y = (max.y - min.y + 1) as usize;
        let size_z = (max.z - min.z + 1) as usize;
        let mut ids = vec![Block::AIR.default_state.id; size_x * size_y * size_z];
        let (bottom, top) = (min.y.max(self.get_bottom_y()), max.y.min(self.get_top_y()));
        let chunk_width = CHUNK_WIDTH as i32;
        for chunk_z in get_section_cord(min.z)..=get_section_cord(max.z) {
            for chunk_x in get_section_cord(min.x)..=get_section_cord(max.x) {
                self.level
                    .read_chunk_sync(&Vector2::new(chunk_x, chunk_z), |chunk| {
                        let sections = chunk
                            .section
                            .block_sections
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let (start_x, start_z) = (chunk_x * chunk_width, chunk_z * chunk_width);
                        for z in min.z.max(start_z)..=max.z.min(start_z + chunk_width - 1) {
                            for y in bottom..=top {
                                // `ChunkSections::get_block_absolute_y`.
                                let Ok(relative_y) = usize::try_from(y - chunk.section.min_y)
                                else {
                                    continue;
                                };
                                let Some(section) = sections.get(relative_y / CHUNK_WIDTH) else {
                                    continue;
                                };
                                let row =
                                    ((z - min.z) as usize * size_y + (y - min.y) as usize) * size_x;
                                for x in min.x.max(start_x)..=max.x.min(start_x + chunk_width - 1) {
                                    ids[row + (x - min.x) as usize] = section.get(
                                        (x - start_x) as usize,
                                        relative_y % CHUNK_WIDTH,
                                        (z - start_z) as usize,
                                    );
                                }
                            }
                        }
                    });
            }
        }
        ids
    }

    /// Gets the `BlockState` from the block registry. Returns Air if the block state was not found.
    pub fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id(position);
        BlockState::from_id(id)
    }

    /// Gets the Block + Block state from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state(
        &self,
        position: &BlockPos,
    ) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state_id(position);
        BlockState::from_id_with_block(id)
    }

    /// Gets the Block + state id from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state_id(&self, position: &BlockPos) -> (&'static Block, BlockStateId) {
        let id = self.get_block_state_id(position);
        (Block::from_state_id(id), id)
    }

    /// Updates neighboring blocks of a block with a specified source block
    pub fn update_neighbors_at(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        source_block: &Block,
        except: Option<BlockDirection>,
    ) {
        neighbor_updater::update_neighbors_at(self, block_pos, source_block, except);
    }

    /// Updates neighboring blocks of a block
    pub fn update_neighbors(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        except: Option<BlockDirection>,
    ) {
        let source_block = self.get_block(block_pos);
        self.update_neighbors_at(block_pos, source_block, except);
    }

    pub fn update_neighbor(self: &Arc<Self>, neighbor_block_pos: &BlockPos, source_block: &Block) {
        neighbor_updater::update_neighbor(self, neighbor_block_pos, source_block);
    }

    fn execute_neighbor_update(
        self: &Arc<Self>,
        position: &BlockPos,
        source_position: &BlockPos,
        source_block: &Block,
        include_fluid: bool,
    ) {
        let (block, fluid) = if include_fluid {
            let (block, fluid) = self.get_block_and_fluid(position);
            (block, Some(fluid))
        } else {
            (self.get_block(position), None)
        };

        let mut event = crate::plugin::api::events::block::block_physics::BlockPhysicsEvent::new(
            *position,
            *source_position,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
            pumpkin_block.on_neighbor_update(OnNeighborUpdateArgs {
                world: self,
                block,
                position,
                source_block,
                notify: false,
            });
        }

        if let Some(fluid) = fluid
            && let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id)
        {
            pumpkin_fluid.on_neighbor_update(self, fluid, position, false);
        }
    }

    /// Vanilla `BlockEntity.setChanged` after a block entity's data changed. The chunk is
    /// already marked dirty by [`Self::add_block_entity`].
    pub fn block_entity_set_changed(self: &Arc<Self>, pos: &BlockPos) {
        let block = self.get_block(pos);
        if !block.is_air() {
            self.update_neighbour_for_output_signal(pos, block);
        }
    }

    pub fn update_neighbour_for_output_signal(
        self: &Arc<Self>,
        pos: &BlockPos,
        changed_block: &Block,
    ) {
        for direction in BlockDirection::horizontal() {
            let mut relative_pos = pos.offset(direction.to_offset());
            if self.is_loaded(&relative_pos) {
                let state = self.get_block_state(&relative_pos);
                if state.id.to_block() == &Block::COMPARATOR {
                    self.update_neighbor(&relative_pos, changed_block);
                } else if state.is_solid_block() {
                    relative_pos = relative_pos.offset(direction.to_offset());
                    if self.is_loaded(&relative_pos) {
                        let second_state = self.get_block_state(&relative_pos);
                        if second_state.id.to_block() == &Block::COMPARATOR {
                            self.update_neighbor(&relative_pos, changed_block);
                        }
                    }
                }
            }
        }
    }

    /// Sends output-signal updates for block entities changed this tick, in list order.
    fn flush_comparator_updates(self: &Arc<Self>, block_entities: &[Arc<dyn BlockEntity>]) {
        for be in block_entities {
            // Vanilla `BlockEntity.setChanged` -> `Level.updateNeighbourForOutputSignal`.
            if !be.is_comparator_dirty() {
                continue;
            }
            be.clear_comparator_dirty();
            let pos = be.get_position();
            // The list is a snapshot, so the chunk may be gone by now.
            if let Some(state_id) = self.get_block_state_id_if_loaded(&pos) {
                self.update_neighbour_for_output_signal(&pos, state_id.to_block());
            }
        }
    }

    pub fn update_from_neighbor_shapes(
        self: &Arc<Self>,
        state_id: BlockStateId,
        pos: &BlockPos,
    ) -> BlockStateId {
        let mut current_state_id = state_id;
        for direction in BlockDirection::all() {
            let block = Block::from_state_id(current_state_id);
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = self.get_block_state_id(&neighbor_pos);
            current_state_id = self.block_registry.get_state_for_neighbor_update(
                self,
                block,
                current_state_id,
                pos,
                direction,
                &neighbor_pos,
                neighbor_state_id,
            );
        }
        current_state_id
    }

    pub fn replace_with_state_for_neighbor_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        flags: BlockFlags,
    ) {
        neighbor_updater::update_shape(self, block_pos, direction, flags);
    }

    /// Vanilla `Level.neighborShapeChanged`: the shape update for `block_pos` when its neighbour
    /// in `direction` became `neighbor_state_id`.
    pub fn neighbor_shape_changed(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        neighbor_pos: &BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    ) {
        neighbor_updater::shape_update(
            self,
            block_pos,
            direction,
            neighbor_pos,
            neighbor_state_id,
            flags,
        );
    }

    fn execute_shape_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        neighbor_pos: &BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    ) {
        let (block, block_state_id) = self.get_block_and_state_id(block_pos);

        if flags.contains(BlockFlags::SKIP_REDSTONE_WIRE_STATE_REPLACEMENT)
            && *block == Block::REDSTONE_WIRE
        {
            return;
        }

        let new_state_id = self.block_registry.get_state_for_neighbor_update(
            self,
            block,
            block_state_id,
            block_pos,
            direction,
            neighbor_pos,
            neighbor_state_id,
        );

        if new_state_id != block_state_id {
            if is_air(new_state_id) {
                self.destroy_block(block_pos, None, flags | BlockFlags::NOTIFY_ALL);
            } else {
                self.set_block_state(block_pos, new_state_id, flags);
            }
        }
    }

    /// Returns whether monsters can be spawned in the world
    pub fn should_spawn_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs
            && level_data.game_rules.spawn_monsters
            && level_data.difficulty != Difficulty::Peaceful
    }

    /// The saved NBT of the block entity at the position, if any.
    pub fn get_block_entity_nbt(&self, block_pos: &BlockPos) -> Option<NbtCompound> {
        self.get_block_entity(block_pos)
            .map(|be| block_entity_nbt(be.as_ref()))
    }

    /// Like [`Self::get_block_entity_nbt`], for a caller already inside `read_chunk_sync`
    /// of the chunk holding `block_pos`. Reading that chunk again could deadlock.
    pub fn get_block_entity_nbt_in_chunk(
        &self,
        chunk: &ChunkData,
        block_pos: &BlockPos,
    ) -> Option<NbtCompound> {
        if let Some(nbt) = self
            .block_entities
            .get(&block_pos.chunk_position())
            .and_then(|m| m.get(block_pos).map(|be| block_entity_nbt(be.as_ref())))
        {
            return Some(nbt);
        }
        let entry = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(block_pos)
            .cloned();
        entry.map(ChunkBlockEntity::into_nbt)
    }

    pub fn get_block_entity(&self, block_pos: &BlockPos) -> Option<Arc<dyn BlockEntity>> {
        let chunk_pos = block_pos.chunk_position();
        if let Some(entity) = self
            .block_entities
            .get(&chunk_pos)
            .and_then(|m| m.get(block_pos).cloned())
        {
            return Some(entity);
        }

        let nbt = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(block_pos)
                    .cloned()
            })
            .flatten()?
            .into_nbt();
        if let Some(custom_data) = nbt
            .get_compound("PumpkinCustomData")
            .or_else(|| nbt.get_compound("BukkitValues"))
        {
            self.custom_block_entity_data
                .insert(*block_pos, custom_data.clone());
        }
        let entity = block_entity_from_nbt(&nbt)?;
        self.set_block_entity_world(entity.as_ref());
        let unmodelled = unmodelled_block_entity_fields(entity.as_ref(), &nbt);
        if unmodelled.is_empty() {
            self.unmodelled_block_entity_nbt.remove(block_pos);
        } else {
            self.unmodelled_block_entity_nbt
                .insert(*block_pos, unmodelled);
        }
        self.block_entities
            .entry(chunk_pos)
            .or_default()
            .insert(*block_pos, entity.clone());
        self.block_entity_tickers.add(&entity);
        self.block_listeners.update(entity.as_ref());
        Some(entity)
    }

    fn bedrock_block_entity_data(
        &self,
        state_id: BlockStateId,
        position: BlockPos,
    ) -> Option<NbtCompound> {
        self.get_block_entity(&position)?
            .bedrock_block_actor_data(state_id)
    }

    /// Builds Bedrock block actor tags that are not represented by Java block states alone.
    pub fn bedrock_chunk_block_actors(&self, chunk: &ChunkData) -> Vec<NbtCompound> {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let live_entities: FxHashMap<_, _> = self
            .block_entities
            .get(&chunk_pos)
            .map(|entities| {
                entities
                    .iter()
                    .map(|(position, entity)| (*position, entity.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // Cloned out first: a live block entity's data locks its own state.
        let pending: Vec<(BlockPos, ChunkBlockEntity)> = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(position, _)| !live_entities.contains_key(position))
            .map(|(position, entry)| (*position, entry.clone()))
            .collect();

        live_entities
            .iter()
            .filter_map(|(position, entity)| {
                let relative = position.chunk_relative_position();
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .and_then(|state_id| {
                        bedrock_chest_block_actor(state_id, *position)
                            .or_else(|| entity.bedrock_block_actor_data(state_id))
                    })
            })
            .chain(pending.iter().filter_map(|(position, entry)| {
                let relative = position.chunk_relative_position();
                let state_id = chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )?;
                bedrock_chest_block_actor(state_id, *position).or_else(|| {
                    block_entity_from_nbt(&entry.nbt())?.bedrock_block_actor_data(state_id)
                })
            }))
            .collect()
    }

    /// Vanilla `BlockEntity.setLevel`, for the containers that unpack their loot table into it
    /// and the block entities whose container writes change their block.
    fn set_block_entity_world(&self, block_entity: &dyn BlockEntity) {
        let Some(world) = self.server.upgrade().and_then(|server| {
            server
                .worlds
                .load()
                .iter()
                .find(|world| std::ptr::eq(world.as_ref(), self))
                .cloned()
        }) else {
            return;
        };
        if let Some(loot) = block_entity.container_loot() {
            loot.set_world(&world);
        }
        block_entity.set_world(Arc::downgrade(&world));
    }

    pub fn add_block_entity(&self, block_entity: Arc<dyn BlockEntity>) {
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        // A different kind of block entity does not inherit what the last one left behind.
        let replaces_same_kind = self.block_entities.get(&chunk_pos).is_some_and(|entities| {
            entities
                .get(&block_pos)
                .is_some_and(|old| old.resource_location() == block_entity.resource_location())
        });
        if !replaces_same_kind {
            self.unmodelled_block_entity_nbt.remove(&block_pos);
        }
        let state = self.get_block_state(&block_pos);

        if let Some(nbt) = block_entity.update_packet_nbt(state.id) {
            let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        }

        if let Some(data) = bedrock_chest_block_actor(state.id, block_pos)
            .or_else(|| block_entity.bedrock_block_actor_data(state.id))
        {
            self.broadcast_to_chunk_bedrock(chunk_pos, &CBlockActorData::new(block_pos, data));
        }

        self.set_block_entity_world(block_entity.as_ref());
        self.block_listeners.update(block_entity.as_ref());
        self.block_entity_tickers.add(&block_entity);
        self.store_live_block_entity(&block_entity);
        self.block_entities
            .entry(chunk_pos)
            .or_default()
            .insert(block_pos, block_entity);
    }

    /// A block entity's full data as vanilla `saveWithFullMetadata` gives it, with the fields
    /// Pumpkin keeps without modelling.
    pub fn block_entity_data(&self, block_entity: &dyn BlockEntity) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        block_entity.write_internal(&mut nbt);
        if let Some(unmodelled) = self
            .unmodelled_block_entity_nbt
            .get(&block_entity.get_position())
        {
            for (name, tag) in &unmodelled.child_tags {
                if !nbt.has(name) {
                    nbt.put(name, tag.clone());
                }
            }
        }
        nbt
    }

    /// The rest of vanilla `BlockEntity.applyComponents` after
    /// [`BlockEntity::apply_item_components`]: the placed item's components that the block
    /// entity doesn't read are kept in its `components` field. Vanilla collects exactly the
    /// components it reads, so the ones [`BlockEntity::collect_item_components`] gives back
    /// count as read.
    pub fn keep_placed_item_components(&self, block_entity: &dyn BlockEntity, stack: &ItemStack) {
        let mut implicit = ItemStack::new(1, stack.item);
        block_entity.collect_item_components(&mut implicit);
        let mut components = NbtCompound::new();
        for (id, component) in &stack.patch {
            let Some(component) = component else {
                continue;
            };
            if !id.is_persistent()
                || matches!(
                    id,
                    DataComponent::BlockEntityData | DataComponent::BlockState
                )
                || implicit.patch.iter().any(|(read, _)| read == id)
            {
                continue;
            }
            let tag = component.write_data();
            if !matches!(tag, pumpkin_nbt::tag::NbtTag::End) {
                components.put(id.to_name(), tag);
            }
        }
        let position = block_entity.get_position();
        let mut unmodelled = self
            .unmodelled_block_entity_nbt
            .entry(position)
            .or_default();
        if components.is_empty() {
            unmodelled.child_tags.remove(BLOCK_ENTITY_COMPONENTS_TAG);
        } else {
            unmodelled.put_compound(BLOCK_ENTITY_COMPONENTS_TAG, components);
        }
        let empty = unmodelled.is_empty();
        drop(unmodelled);
        if empty {
            self.unmodelled_block_entity_nbt
                .remove_if(&position, |_, unmodelled| unmodelled.is_empty());
        }
    }

    /// Vanilla `BlockEntity.collectComponents`: the components kept from the placed item, then
    /// the ones the block entity collects itself.
    pub fn collect_block_entity_components(
        &self,
        block_entity: &dyn BlockEntity,
        stack: &mut ItemStack,
    ) {
        if let Some(unmodelled) = self
            .unmodelled_block_entity_nbt
            .get(&block_entity.get_position())
            && let Some(components) = unmodelled.get_compound(BLOCK_ENTITY_COMPONENTS_TAG)
        {
            for (name, tag) in &components.child_tags {
                if let Some(id) = DataComponent::try_from_name(name)
                    && let Some(component) = pumpkin_data::data_component_impl::read_data(id, tag)
                {
                    stack.patch.retain(|(seen, _)| *seen != id);
                    stack.patch.push((id, Some(component)));
                }
            }
        }
        block_entity.collect_item_components(stack);
    }

    /// Loads `nbt` into the block entity at its position (vanilla `loadWithComponents`), keeping
    /// the fields Pumpkin doesn't model as they are in `nbt`. Returns whether the modelled data
    /// changed.
    ///
    /// Vanilla loads into the live object, so open menus show the new contents. A container
    /// whose items are all that changed is updated the same way; anything else is replaced,
    /// which closes its menus since the opened block entity is gone.
    pub fn load_block_entity_data(
        self: &Arc<Self>,
        block_entity: &Arc<dyn BlockEntity>,
        nbt: &NbtCompound,
    ) -> bool {
        let Some(loaded) = reload_block_entity(block_entity.as_ref(), nbt) else {
            return false;
        };
        loaded.loaded_in_world(self);
        let before = block_entity_nbt(block_entity.as_ref());
        let written = block_entity_nbt(loaded.as_ref());
        let changed = before != written;
        let unmodelled = unmodelled_block_entity_fields(loaded.as_ref(), nbt);
        // Before `add_block_entity`, which saves the chunk's copy with these fields.
        let pos = loaded.get_position();
        if unmodelled.is_empty() {
            self.unmodelled_block_entity_nbt.remove(&pos);
        } else {
            self.unmodelled_block_entity_nbt.insert(pos, unmodelled);
        }
        if load_items_in_place(block_entity, &loaded, before, written) {
            self.add_block_entity(block_entity.clone());
        } else {
            self.add_block_entity(loaded);
        }
        changed
    }

    pub fn add_block_entity_nbt(&self, block_pos: BlockPos, nbt: &NbtCompound) {
        if self
            .level
            .read_chunk_sync(&block_pos.chunk_position(), |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(block_pos, ChunkBlockEntity::Saved(nbt.clone()));
                chunk.mark_dirty(true);
            })
            .is_some()
        {
            self.pending_block_entity_migrations
                .push(block_pos.chunk_position());
        }
    }

    pub fn remove_block_entity(&self, block_pos: &BlockPos) {
        let chunk_pos = block_pos.chunk_position();
        // The NBT copy also serves lazy loading; leaving it revives removed entities.
        let removed_pending = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let removed = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(block_pos)
                    .is_some();
                if removed {
                    chunk.mark_dirty(true);
                }
                removed
            })
            .unwrap_or(false);
        let removed =
            self.block_entities
                .get_mut(&chunk_pos)
                .is_some_and(|mut chunk_block_entities| {
                    chunk_block_entities.remove(block_pos).is_some()
                });
        self.block_entity_tickers.remove(block_pos);
        self.block_listeners.remove(block_pos);
        self.custom_block_entity_data.remove(block_pos);
        self.unmodelled_block_entity_nbt.remove(block_pos);
        if removed || removed_pending {
            // Drop the chunk's map once its last block entity is gone.
            self.block_entities
                .remove_if(&chunk_pos, |_, entities| entities.is_empty());
            self.level.read_chunk_sync(&chunk_pos, |chunk| {
                chunk.mark_dirty(true);
            });
        }
    }

    /// The block half of vanilla `LevelChunk.postProcessGeneration`, which vanilla runs when a
    /// chunk starts ticking. `migrate_pending_block_entities` is the block entity half.
    fn post_process_generation(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let Some((sections, min_section_y)) = self.level.read_chunk_sync(&chunk_pos, |chunk| {
            let sections = std::mem::take(
                &mut *chunk
                    .post_processing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            if !sections.is_empty() {
                chunk.mark_dirty(true);
            }
            (sections, chunk.section.min_y >> 4)
        }) else {
            return;
        };
        for (index, offsets) in sections.into_iter().enumerate() {
            for packed in offsets {
                let pos = unpack_offset_coordinates(
                    packed,
                    min_section_y + index as i32,
                    chunk_pos.x,
                    chunk_pos.y,
                );
                let state_id = self.get_block_state_id(&pos);
                let fluid = Self::get_fluid_from_state_id(state_id);
                if let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id) {
                    pumpkin_fluid.on_scheduled_tick(self, fluid, &pos);
                }

                if Fluid::from_state_id(state_id).is_some() {
                    // `LiquidBlock.tick`
                    if bubble_column::is_source_water_state(state_id) {
                        let below_state = self.get_block_state_id(&pos.down());
                        bubble_column::update_column(self, pos, below_state);
                    }
                } else {
                    let new_state_id = self.update_from_neighbor_shapes(state_id, &pos);
                    if new_state_id != state_id {
                        // Vanilla doesn't tell clients (flags 276) because it only sends a chunk
                        // once it ticks; Pumpkin may have sent it already.
                        self.set_block_state(
                            &pos,
                            new_state_id,
                            BlockFlags::NOTIFY_LISTENERS
                                | BlockFlags::UPDATE_KNOWN_SHAPE
                                | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
                        );
                    }
                }
            }
        }
    }

    fn migrate_pending_block_entities(&self, chunk_pos: Vector2<i32>) {
        let positions: Vec<BlockPos> = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                remove_invalid_pending_block_entities(chunk)
            })
            .unwrap_or_default();
        for pos in positions {
            let already_loaded = self
                .block_entities
                .get(&chunk_pos)
                .is_some_and(|m| m.contains_key(&pos));
            if !already_loaded && let Some(entity) = self.get_block_entity(&pos) {
                self.update_block_entity(&entity);
            }
        }
    }

    /// Vanilla `BlockEntity.setChanged` without a client update: the chunk keeps the changed
    /// block entity's data for saving.
    pub fn mark_block_entity_changed(&self, block_entity: &Arc<dyn BlockEntity>) {
        self.store_live_block_entity(block_entity);
    }

    /// Keeps the live block entity in its chunk's data, serialized only when the chunk is saved
    /// or sent, so a chunk written out on unload before `save_block_entities` gets to it still
    /// has it. The fields the world keeps beside it are copied as they are now.
    fn store_live_block_entity(&self, block_entity: &Arc<dyn BlockEntity>) {
        let position = block_entity.get_position();
        let live = LiveBlockEntityData {
            block_entity: block_entity.clone(),
            custom_data: self
                .custom_block_entity_data
                .get(&position)
                .filter(|custom_data| !custom_data.is_empty())
                .map(|custom_data| custom_data.clone()),
            unmodelled: self
                .unmodelled_block_entity_nbt
                .get(&position)
                .map(|unmodelled| unmodelled.clone()),
        };
        let replaced = self
            .level
            .read_chunk_sync(&position.chunk_position(), |chunk| {
                let replaced = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(position, ChunkBlockEntity::Live(Arc::new(live)));
                chunk.mark_dirty(true);
                replaced
            });
        // Dropped outside the lock: it may hold the last reference to a replaced block entity.
        drop(replaced);
    }

    pub fn update_block_entity(&self, block_entity: &Arc<dyn BlockEntity>) {
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        let state = self.get_block_state(&block_pos);

        if let Some(nbt) = block_entity.update_packet_nbt(state.id) {
            let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        }
        self.store_live_block_entity(block_entity);

        if let Some(data) = bedrock_chest_block_actor(state.id, block_pos)
            .or_else(|| block_entity.bedrock_block_actor_data(state.id))
        {
            self.broadcast_to_chunk_bedrock(chunk_pos, &CBlockActorData::new(block_pos, data));
        }
    }

    #[must_use]
    pub fn intersects_aabb_with_hit(
        from: Vector3<f64>,
        to: Vector3<f64>,
        min: Vector3<f64>,
        max: Vector3<f64>,
    ) -> Option<(f64, BlockDirection, Vector3<f64>)> {
        let dir = to.sub(&from);
        let mut tmin: f64 = 0.0;
        let mut tmax: f64 = 1.0;

        let mut hit_axis = None;
        let mut hit_is_min = false;

        macro_rules! check_axis {
            ($axis:ident, $dir_axis:ident, $min_axis:ident, $max_axis:ident) => {{
                if dir.$dir_axis.abs() < 1e-8 {
                    if from.$dir_axis < min.$min_axis || from.$dir_axis > max.$max_axis {
                        return None;
                    }
                } else {
                    let inv_d = 1.0 / dir.$dir_axis;
                    let t_near = (min.$min_axis - from.$dir_axis) * inv_d;
                    let t_far = (max.$max_axis - from.$dir_axis) * inv_d;

                    let (t_entry, t_exit, is_min_face) = if inv_d >= 0.0 {
                        (t_near, t_far, true)
                    } else {
                        (t_far, t_near, false)
                    };

                    if t_entry > tmin {
                        tmin = t_entry;
                        hit_axis = Some(stringify!($axis));
                        hit_is_min = is_min_face;
                    }
                    tmax = tmax.min(t_exit);
                    if tmax < tmin {
                        return None;
                    }
                }
            }};
        }

        check_axis!(x, x, x, x);
        check_axis!(y, y, y, y);
        check_axis!(z, z, z, z);

        if tmax < 0.0 || tmin > 1.0 {
            return None;
        }

        let direction = match (hit_axis, hit_is_min) {
            (Some("x"), true) => BlockDirection::West,
            (Some("x"), false) => BlockDirection::East,
            (Some("y"), true) => BlockDirection::Down,
            (Some("y"), false) => BlockDirection::Up,
            (Some("z"), true) => BlockDirection::North,
            (Some("z"), false) => BlockDirection::South,
            _ => {
                if dir.y < 0.0 {
                    BlockDirection::Up
                } else if dir.y > 0.0 {
                    BlockDirection::Down
                } else {
                    BlockDirection::North
                }
            }
        };

        let t_hit = tmin.max(0.0);
        let hit_pos = from + dir * t_hit;
        Some((t_hit, direction, hit_pos))
    }

    /// Clips the segment against the outline shapes of `state`. A shapeless block,
    /// air above all, cannot be hit.
    fn clip_outline_shapes(
        state: &BlockState,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        let mut closest_hit: Option<(f64, BlockDirection, Vector3<f64>)> = None;

        for shape in state.get_block_outline_shapes_at(block_pos) {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            if let Some((t, dir, hit_pos)) =
                Self::intersects_aabb_with_hit(from, to, world_min, world_max)
                && closest_hit
                    .as_ref()
                    .is_none_or(|(closest_t, _, _)| t < *closest_t)
            {
                closest_hit = Some((t, dir, hit_pos));
            }
        }

        closest_hit.map(|(_, dir, hit_pos)| (dir, hit_pos))
    }

    pub fn ray_outline_check_detailed(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        Self::clip_outline_shapes(self.get_block_state(block_pos), block_pos, from, to)
    }

    fn ray_outline_check(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> (bool, Option<BlockDirection>) {
        if let Some((dir, _)) = self.ray_outline_check_detailed(block_pos, from, to) {
            (true, Some(dir))
        } else {
            let state = self.get_block_state(block_pos);
            if state.outline_shapes.is_empty() {
                (true, None)
            } else {
                (false, None)
            }
        }
    }

    /// Traces a ray through the world, testing blocks and fluids according to `context`.
    /// Vanilla: `BlockGetter.clip(ClipContext)`.
    pub fn clip(
        &self,
        context: &pumpkin_world::clip::ClipContext,
    ) -> pumpkin_world::clip::BlockHitResult {
        pumpkin_world::clip::clip(self, context)
    }

    /// The world border part of vanilla `CollisionGetter.clipIncludingBorder`: for a ray from
    /// `from` inside the border that stops at `to` (its block hit or its end) outside of it,
    /// where it leaves the border and the face it hits there.
    #[must_use]
    pub fn clip_world_border(
        &self,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(Vector3<f64>, BlockDirection)> {
        let border = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !border.contains(from.x, from.z) || border.contains(to.x, to.z) {
            return None;
        }
        let delta = to - from;
        Some((
            border.clamp_vec3_to_bound(to),
            BlockDirection::get_nearest(delta.x, delta.y, delta.z),
        ))
    }

    pub fn ray_trace_block(
        &self,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        include_fluids: bool,
    ) -> Option<(BlockPos, BlockDirection, Vector3<f64>)> {
        let fluid = if include_fluids {
            pumpkin_world::clip::ClipFluid::Any
        } else {
            pumpkin_world::clip::ClipFluid::None
        };
        let hit = self.clip(&pumpkin_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            pumpkin_world::clip::ClipBlock::Outline,
            fluid,
        ));
        if hit.is_miss {
            None
        } else {
            Some((hit.block_pos, hit.direction, hit.location))
        }
    }

    pub fn ray_trace_entities(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Vec<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        if start == end {
            return Vec::new();
        }

        let min_x = start.x.min(end.x) - 1.0;
        let max_x = start.x.max(end.x) + 1.0;
        let min_y = start.y.min(end.y) - 1.0;
        let max_y = start.y.max(end.y) + 1.0;
        let min_z = start.z.min(end.z) - 1.0;
        let max_z = start.z.max(end.z) + 1.0;
        let ray_box = BoundingBox::new(
            Vector3::new(min_x, min_y, min_z),
            Vector3::new(max_x, max_y, max_z),
        );

        let mut hits = Vec::new();

        for entity in self.entity_index.query(&self.entities, ray_box) {
            let bb = entity.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((entity, hit_pos, distance, t));
            }
        }

        for player in self
            .entity_index
            .query_players(self.players.load_full(), ray_box)
        {
            let bb = player.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((player as Arc<dyn EntityBase>, hit_pos, distance, t));
            }
        }

        hits.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
        hits.into_iter()
            .map(|(ent, hit_pos, dist, _)| (ent, hit_pos, dist))
            .collect()
    }

    /// Returns the closest entity the segment from `start` to `end` hits, or
    /// `None`. Convenience wrapper over [`Self::ray_trace_entities`].
    pub fn ray_trace_entity(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Option<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        self.ray_trace_entities(start, end).into_iter().next()
    }

    /// Traces the block grid from `start_pos` to `end_pos` (vanilla
    /// `Block.clip` semantics) and returns the first block the ray actually
    /// passes through whose outline collides and whose `hit_check` returns
    /// true, together with the direction reported for that hit. The start
    /// block is tested like any other; since the ray begins inside it, the
    /// reported direction there is a fallback rather than a true entry face.
    /// Returns `None` when nothing is hit or the ray starts and ends in the
    /// same block.
    pub fn raycast(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
    ) -> Option<(BlockPos, BlockDirection)> {
        if start_pos == end_pos {
            return None;
        }

        let adjust = -1.0e-7f64;
        let to = end_pos.lerp(&start_pos, adjust);
        let from = start_pos.lerp(&end_pos, adjust);

        let mut block = BlockPos::floored(from.x, from.y, from.z);

        if hit_check(&block, self) {
            let (collision, direction) = self.ray_outline_check(&block, from, to);
            if let Some(dir) = direction
                && collision
            {
                return Some((block, dir));
            }
        }

        let difference = to.sub(&from);

        let step = difference.sign();

        let delta = Vector3::new(
            if step.x == 0 {
                f64::MAX
            } else {
                (f64::from(step.x)) / difference.x
            },
            if step.y == 0 {
                f64::MAX
            } else {
                (f64::from(step.y)) / difference.y
            },
            if step.z == 0 {
                f64::MAX
            } else {
                (f64::from(step.z)) / difference.z
            },
        );

        let mut next = Vector3::new(
            delta.x
                * (if step.x > 0 {
                    1.0 - (from.x - from.x.floor())
                } else {
                    from.x - from.x.floor()
                }),
            delta.y
                * (if step.y > 0 {
                    1.0 - (from.y - from.y.floor())
                } else {
                    from.y - from.y.floor()
                }),
            delta.z
                * (if step.z > 0 {
                    1.0 - (from.z - from.z.floor())
                } else {
                    from.z - from.z.floor()
                }),
        );

        while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
            let block_direction = match (next.x, next.y, next.z) {
                (x, y, z) if x < y && x < z => {
                    block.0.x += step.x;
                    next.x += delta.x;
                    if step.x > 0 {
                        BlockDirection::West
                    } else {
                        BlockDirection::East
                    }
                }
                (_, y, z) if y < z => {
                    block.0.y += step.y;
                    next.y += delta.y;
                    if step.y > 0 {
                        BlockDirection::Down
                    } else {
                        BlockDirection::Up
                    }
                }
                _ => {
                    block.0.z += step.z;
                    next.z += delta.z;
                    if step.z > 0 {
                        BlockDirection::North
                    } else {
                        BlockDirection::South
                    }
                }
            };

            if hit_check(&block, self) {
                let (collision, direction) = self.ray_outline_check(&block, from, to);
                if collision {
                    if let Some(dir) = direction {
                        return Some((block, dir));
                    }
                    return Some((block, block_direction));
                }
            }
        }

        None
    }

    /// Broadcasts a packet to all players who currently have the target chunk loaded.
    pub fn broadcast_to_chunk<P: ClientPacket>(&self, chunk_pos: Vector2<i32>, packet: &P) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn broadcast_to_chunk_bedrock<P: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        packet: &P,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter_map(|player| {
            if player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
            {
                return Some(client);
            }
            None
        });
        Self::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn broadcast_to_chunk_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to chunk watchers, excluding specific players.
    pub fn broadcast_to_chunk_except<P: ClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        packet: &P,
    ) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn broadcast_to_chunk_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    pub fn emit_game_event(&self, event_key: impl Into<String>, position: Vector3<f64>) {
        self.emit_game_event_with_context(
            event_key,
            position,
            &game_event::GameEventContext {
                source_entity: None,
                affected_state: None,
            },
        );
    }

    pub fn emit_game_event_with_context(
        &self,
        event_key: impl Into<String>,
        position: Vector3<f64>,
        context: &game_event::GameEventContext<'_>,
    ) {
        let mut event = crate::plugin::api::events::world::generic_game::GenericGameEvent::new(
            event_key.into(),
            position,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }
        if let Some(kind) = pumpkin_data::game_event::GameEvent::from_name(&event.event_key) {
            self.post_game_event(kind, event.position, context);
        }
    }

    pub async fn unload(self: &Arc<Self>) {
        let mut event =
            crate::plugin::api::events::world::world_load::WorldUnloadEvent::new(self.clone());
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;
        }
    }

    /// Writes the live entities into their chunks' saved data, as vanilla's autosave does,
    /// so entities survive a crash or a killed process and not only a clean stop.
    pub async fn autosave_entities(&self) {
        let entities = self.entities.load_full();
        self.save_entities_by_chunk(&entities, self.level.live_entity_chunk_positions())
            .await;
        self.level.save_loaded_entity_chunks().await;
    }

    /// Writes the POI data, then drops the regions no loaded chunk is in so the POIs of
    /// every region ever visited don't stay in memory.
    pub fn save_poi(&self) {
        let mut portal_poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = portal_poi.save_all() {
            error!("Failed to save POI data: {e}");
            return;
        }
        portal_poi.unload_regions(|rx, rz| {
            (0..32).any(|x| {
                (0..32).any(|z| {
                    self.level
                        .is_chunk_loaded(&Vector2::new(rx * 32 + x, rz * 32 + z))
                })
            })
        });
    }

    pub async fn save(&self) {
        self.autosave_entities().await;

        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }
        self.save_world_border();
        self.save_chunk_tickets();
        self.save_raids();
        self.save_dragon_fight();

        self.save_poi();

        {
            let custom_data = self
                .custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !custom_data.is_empty() {
                let custom_data_path = self
                    .level
                    .level_folder
                    .root_folder
                    .join("pumpkin_custom_data.nbt");
                let nbt = pumpkin_nbt::Nbt::from(custom_data.clone());
                let _ = std::fs::write(custom_data_path, nbt.write());
            }
        }

        self.level
            .should_save
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.level.level_channel.notify();

        let mut save_event = crate::plugin::api::events::world::world_save::WorldSaveEvent::new(
            format!("{:?}", self.dimension),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut save_event).await;
        }
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }

    pub fn set_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        value: pumpkin_nbt::tag::NbtTag,
    ) {
        let mut entry = self.custom_block_entity_data.entry(*pos).or_default();
        let mut namespace_data = entry
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        entry.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
    ) -> Option<pumpkin_nbt::tag::NbtTag> {
        self.custom_block_entity_data
            .get(pos)?
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) {
        if let Some(mut entry) = self.custom_block_entity_data.get_mut(pos) {
            let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
                entry.child_tags.remove(namespace)
            else {
                return;
            };

            namespace_data.child_tags.remove(key);
            if !namespace_data.is_empty() {
                entry.child_tags.insert(
                    namespace.into(),
                    pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
                );
            }
        }
    }

    pub fn has_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) -> bool {
        self.get_block_entity_custom_data(pos, namespace, key)
            .is_some()
    }

    pub fn populate_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut populate_event =
            crate::plugin::api::events::world::chunk_populate::ChunkPopulateEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut populate_event);
        }
    }

    pub fn unload_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut unload_event =
            crate::plugin::api::events::world::chunk_unload::ChunkUnloadEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    pub fn load_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut load_event =
            crate::plugin::api::events::world::entities_load::EntitiesLoadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut load_event);
        }
    }

    pub fn unload_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut unload_event =
            crate::plugin::api::events::world::entities_unload::EntitiesUnloadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<crate::world::loot::LootTableHandle> {
        self.server.upgrade().map_or_else(
            || {
                let full_key = if key.contains(':') {
                    key.to_string()
                } else {
                    format!("minecraft:{key}")
                };
                pumpkin_data::loot_table::get_loot_table(key)
                    .or_else(|| pumpkin_data::loot_table::get_loot_table(&full_key))
                    .map(crate::world::loot::LootTableHandle::Static)
            },
            |server| server.datapack_manager.get_loot_table(key),
        )
    }

    pub fn generate_loot(&self, loot_table: String) {
        let mut loot_event =
            crate::plugin::api::events::world::loot_generate::LootGenerateEvent::new(loot_table);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut loot_event);
        }
    }

    pub fn skip_time(&self, skip_amount: i64) {
        let mut time_event =
            crate::plugin::api::events::world::time_skip::TimeSkipEvent::new(skip_amount);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut time_event);
        }
    }

    pub fn trigger_raid(&self, pos: BlockPos) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_trigger::RaidTriggerEvent::new(pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn spawn_raid_wave(&self, wave: u32, pos: BlockPos) {
        let mut wave_event =
            crate::plugin::api::events::raid::raid_spawn_wave::RaidSpawnWaveEvent::new(wave, pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut wave_event);
        }
    }

    pub fn finish_raid(&self, victory: bool) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_finish::RaidFinishEvent::new(victory);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn stop_raid(&self, reason: String) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_stop::RaidStopEvent::new(reason);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn async_structure_generate(
        &self,
        world_name: String,
        structure_name: String,
        pos: BlockPos,
    ) {
        let mut event = crate::plugin::api::events::world::async_structure_generate::AsyncStructureGenerateEvent::new(
            world_name,
            structure_name,
            pos,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }

    pub fn async_structure_spawn(&self, world_name: String, structure_name: String, pos: BlockPos) {
        let mut event =
            crate::plugin::api::events::world::async_structure_spawn::AsyncStructureSpawnEvent::new(
                world_name,
                structure_name,
                pos,
            );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }
}

impl BlockAccessor for World {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }
    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state_id_if_loaded(position)
            .map_or(Block::AIR.default_state, BlockState::from_id)
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self
            .get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id);
        BlockState::from_id_with_block(id)
    }
}

fn audible_chunks(volume: f32) -> i32 {
    f64::from(volume.max(1.0)).ceil() as i32
}

fn sound_event_audible_chunks(
    sound: &pumpkin_data::data_component_impl::IdOr<pumpkin_data::data_component_impl::SoundEvent>,
) -> i32 {
    match sound {
        pumpkin_data::data_component_impl::IdOr::Value(event) => event
            .range
            .map_or(1, |range| (f64::from(range) / 16.0).ceil() as i32),
        pumpkin_data::data_component_impl::IdOr::Id(_) => 1,
    }
}

fn bedrock_block_breaking_rate(speed: f32) -> i32 {
    (speed.clamp(0.0, 1.0) * f32::from(u16::MAX)) as i32
}

pub struct WorldPortal(pub Arc<World>);

// Pure Beauty :cap:
impl WorldPortalExt for WorldPortal {
    fn can_place_at(
        &self,
        block: &pumpkin_data::Block,
        state: &BlockState,
        block_accessor: &dyn BlockAccessor,
        block_pos: &BlockPos,
    ) -> bool {
        self.0.block_registry.can_place_at(
            None,
            None,
            block_accessor,
            None,
            block,
            state,
            block_pos,
            None,
            None,
        )
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        self.0.block_registry.mirror(block, state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        self.0.block_registry.rotate(block, state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        cache: &mut dyn GenerationCache,
        biome: &'static Biome,
        chunk_x: i32,
        chunk_z: i32,
    ) {
        natural_spawner::spawn_mobs_for_chunk_generation(&self.0, cache, biome, chunk_x, chunk_z);
    }

    fn spawn_structure_entities(&self, chunk: &mut ProtoChunk, entities: Vec<StructureEntity>) {
        for entity in entities {
            let finalize = entity.finalize;
            if let Some(entity) = self.0.create_structure_entity(entity)
                && self.0.fire_entity_spawn_event(entity.as_ref())
            {
                // The world can't see the biomes of a chunk still being generated, so the parts
                // of `finalizeSpawn` that read them use the chunk's own.
                if finalize && let Some(mob) = entity.get_mob() {
                    let pos = entity.get_entity().block_pos.load().0;
                    mob.finalize_spawn_in_biome(chunk.get_terrain_gen_biome(pos.x, pos.y, pos.z));
                }
                chunk.add_entity(natural_spawner::world_gen_entity_nbt(&entity));
            }
        }
    }
}

struct CubicCurve {
    a: f32,
    b: f32,
    c: f32,
}

impl CubicCurve {
    fn new(v1: f32, v2: f32) -> Self {
        Self {
            a: 3.0 * v1 - 3.0 * v2 + 1.0,
            b: -6.0 * v1 + 3.0 * v2,
            c: 3.0 * v1,
        }
    }

    fn sample(&self, t: f32) -> f32 {
        ((self.a * t + self.b) * t + self.c) * t
    }

    fn sample_gradient(&self, t: f32) -> f32 {
        (3.0 * self.a * t + 2.0 * self.b) * t + self.c
    }
}

/// Calculates the celestial (sun) angle fraction in `[0.0, 1.0]`.
/// Matches vanilla 26.2 `EnvironmentAttributes.SUN_ANGLE` easing with `symmetricCubicBezier(0.362, 0.241)`.
#[must_use]
pub fn calculate_celestial_angle(time_of_day: i64) -> f32 {
    let ticks = time_of_day.rem_euclid(24000);
    let alpha = if ticks < 6000 {
        (ticks + 18000) as f32 / 24000.0
    } else {
        (ticks - 6000) as f32 / 24000.0
    };

    let x_curve = CubicCurve::new(0.362, 0.638);
    let y_curve = CubicCurve::new(0.241, 0.759);

    let mut t = alpha;
    let mut solved = false;
    for _ in 0..4 {
        let error = x_curve.sample(t) - alpha;
        if error.abs() < 1e-5 {
            solved = true;
            break;
        }
        let gradient = x_curve.sample_gradient(t);
        if gradient < 1e-5 {
            break;
        }
        t -= (error / gradient).clamp(-0.25, 0.25);
    }

    if !solved {
        let mut t0 = 0.0f32;
        let mut t1 = 1.0f32;
        for _ in 0..64 {
            if t0 >= t1 {
                break;
            }
            let error = x_curve.sample(t) - alpha;
            if error.abs() < 1e-5 {
                break;
            }
            if error < 0.0 {
                t0 = t;
            } else {
                t1 = t;
            }
            t = f32::midpoint(t1, t0);
        }
    }

    y_curve.sample(t)
}

fn saving_vehicle(entity: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    entity
        .get_entity()
        .get_vehicle()
        .filter(|vehicle| vehicle.get_player().is_none() && !vehicle.get_entity().is_removed())
}

fn is_saved_as_passenger(entity: &dyn EntityBase) -> bool {
    saving_vehicle(entity).is_some()
}

fn saved_chunk_pos(entity: &dyn EntityBase) -> Vector2<i32> {
    saving_vehicle(entity).map_or_else(
        || entity.get_entity().chunk_pos.load(),
        |vehicle| saved_chunk_pos(vehicle.as_ref()),
    )
}

/// A live chunk's records were already spawned, so `fresh` replaces them. Otherwise the
/// records are the only copy of unspawned entities, so they stay and are only replaced by UUID.
fn merge_entity_records(data: &mut Vec<NbtCompound>, live: bool, fresh: Vec<NbtCompound>) {
    if live {
        *data = fresh;
        return;
    }

    for record in fresh {
        if let Some(uuid) = record.get_uuid("UUID") {
            data.retain(|existing| existing.get_uuid("UUID") != Some(uuid));
        }
        data.push(record);
    }
}

fn block_entity_nbt(block_entity: &dyn BlockEntity) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    block_entity.write_internal(&mut nbt);
    nbt
}

/// A block entity's data with the Pumpkin custom data and the fields Pumpkin keeps without
/// modelling.
fn saved_block_entity_nbt(
    block_entity: &dyn BlockEntity,
    custom_data: Option<&NbtCompound>,
    unmodelled: Option<&NbtCompound>,
) -> NbtCompound {
    let mut nbt = block_entity_nbt(block_entity);
    if let Some(custom_data) = custom_data {
        nbt.put_compound("PumpkinCustomData", custom_data.clone());
    }
    if let Some(unmodelled) = unmodelled {
        for (name, tag) in &unmodelled.child_tags {
            if !nbt.has(name) {
                nbt.put(name, tag.clone());
            }
        }
    }
    nbt
}

/// A live block entity in its chunk's data, with the fields the world keeps beside it as they
/// were when it was stored.
struct LiveBlockEntityData {
    block_entity: Arc<dyn BlockEntity>,
    custom_data: Option<NbtCompound>,
    unmodelled: Option<NbtCompound>,
}

impl LiveBlockEntity for LiveBlockEntityData {
    fn id(&self) -> &'static str {
        self.block_entity.resource_location()
    }

    fn saved_nbt(&self) -> NbtCompound {
        saved_block_entity_nbt(
            self.block_entity.as_ref(),
            self.custom_data.as_ref(),
            self.unmodelled.as_ref(),
        )
    }
}

/// The fields of `nbt` that `block_entity`, loaded from it, doesn't write itself but vanilla's
/// block entity keeps. Keys vanilla doesn't read are dropped, like vanilla does on load.
fn unmodelled_block_entity_fields(
    block_entity: &dyn BlockEntity,
    nbt: &NbtCompound,
) -> NbtCompound {
    let written = block_entity_nbt(block_entity);
    let vanilla_fields = vanilla_block_entity_fields(block_entity.resource_location());
    let mut unmodelled = NbtCompound::new();
    for (name, tag) in &nbt.child_tags {
        let vanilla_reads = &**name == BLOCK_ENTITY_COMPONENTS_TAG
            || vanilla_fields.is_none_or(|fields| fields.contains(&&**name));
        if vanilla_reads
            && !written.has(name)
            && !matches!(&**name, "PumpkinCustomData" | "BukkitValues")
        {
            unmodelled.put(name, tag.clone());
        }
    }
    unmodelled
}

/// Copies `loaded`'s items into the `live` container when they are all that differs between
/// the two (`before` and `after` are their saved data). Returns whether it did.
fn load_items_in_place(
    live: &Arc<dyn BlockEntity>,
    loaded: &Arc<dyn BlockEntity>,
    mut before: NbtCompound,
    mut after: NbtCompound,
) -> bool {
    let (Some(live_items), Some(loaded_items)) =
        (live.clone().get_inventory(), loaded.clone().get_inventory())
    else {
        return false;
    };
    before.child_tags.remove("Items");
    after.child_tags.remove("Items");
    if live_items.size() != loaded_items.size() || before != after {
        return false;
    }
    for slot in 0..live_items.size() {
        live_items.set_stack(slot, loaded_items.get_stack(slot));
    }
    true
}

#[cfg(test)]
mod tests {
    use pumpkin_data::{
        Block,
        block_properties::{ChestLikeProperties, ChestType, HorizontalFacing, WaterLikeProperties},
        fluid::Fluid,
    };
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::chunk::{ChunkBlockEntity, ChunkData, io::Dirtiable};
    use std::sync::Arc;
    use uuid::Uuid;

    use super::{
        World, bedrock_block_breaking_rate, bedrock_chest_block_actor, merge_entity_records,
        remove_invalid_pending_block_entities, sound_event_audible_chunks,
    };

    #[test]
    fn sound_events_reach_their_fixed_range() {
        use pumpkin_data::data_component_impl::{IdOr, SoundEvent};
        use pumpkin_data::sound::Sound;

        let fixed = |range| {
            IdOr::Value(SoundEvent {
                sound_name: "minecraft:test".to_string(),
                range,
            })
        };

        assert_eq!(
            sound_event_audible_chunks(&IdOr::Id(Sound::EntityArrowHit)),
            1
        );
        assert_eq!(sound_event_audible_chunks(&fixed(None)), 1);
        assert_eq!(sound_event_audible_chunks(&fixed(Some(16.0))), 1);
        assert_eq!(sound_event_audible_chunks(&fixed(Some(17.0))), 2);
        assert_eq!(sound_event_audible_chunks(&fixed(Some(64.0))), 4);
    }

    fn record(uuid: Option<Uuid>, id: &str) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", id.to_string());
        if let Some(uuid) = uuid {
            nbt.put_uuid("UUID", uuid);
        }
        nbt
    }

    fn ids(data: &[NbtCompound]) -> Vec<&str> {
        data.iter()
            .filter_map(|record| record.get_string("id"))
            .collect()
    }

    #[test]
    fn merge_entity_records_replaces_everything_in_a_live_chunk() {
        let stale = Uuid::from_u128(1);
        let fresh = Uuid::from_u128(2);
        let mut data = vec![record(Some(stale), "minecraft:piglin")];

        merge_entity_records(
            &mut data,
            true,
            vec![record(Some(fresh), "minecraft:zombie")],
        );

        assert_eq!(ids(&data), ["minecraft:zombie"]);
        assert_eq!(data[0].get_uuid("UUID"), Some(fresh));
    }

    #[test]
    fn merge_entity_records_empties_a_live_chunk_with_no_entities_left() {
        let mut data = vec![
            record(Some(Uuid::from_u128(1)), "minecraft:piglin"),
            record(Some(Uuid::from_u128(2)), "minecraft:zombie"),
        ];

        merge_entity_records(&mut data, true, Vec::new());

        assert!(data.is_empty());
    }

    #[test]
    fn merge_entity_records_keeps_unspawned_records_of_a_dormant_chunk() {
        let dormant = Uuid::from_u128(1);
        let mut data = vec![record(Some(dormant), "minecraft:piglin")];

        merge_entity_records(
            &mut data,
            false,
            vec![record(Some(Uuid::from_u128(2)), "minecraft:zombie")],
        );

        assert_eq!(ids(&data), ["minecraft:piglin", "minecraft:zombie"]);
    }

    #[test]
    fn merge_entity_records_replaces_a_same_uuid_record_of_a_dormant_chunk() {
        let shared = Uuid::from_u128(1);
        let mut data = vec![
            record(Some(shared), "minecraft:piglin"),
            record(Some(Uuid::from_u128(2)), "minecraft:zombie"),
        ];

        merge_entity_records(
            &mut data,
            false,
            vec![record(Some(shared), "minecraft:hoglin")],
        );

        assert_eq!(ids(&data), ["minecraft:zombie", "minecraft:hoglin"]);
        assert_eq!(
            data.iter()
                .filter(|r| r.get_uuid("UUID") == Some(shared))
                .count(),
            1
        );
    }

    #[test]
    fn merge_entity_records_never_matches_a_record_without_a_uuid() {
        let mut data = vec![record(None, "minecraft:piglin")];

        merge_entity_records(&mut data, false, vec![record(None, "minecraft:zombie")]);

        assert_eq!(ids(&data), ["minecraft:piglin", "minecraft:zombie"]);
    }

    #[test]
    fn merge_entity_records_is_idempotent_on_a_dormant_chunk() {
        let uuid = Uuid::from_u128(1);
        let mut data = Vec::new();

        for _ in 0..3 {
            merge_entity_records(
                &mut data,
                false,
                vec![record(Some(uuid), "minecraft:piglin")],
            );
        }

        assert_eq!(ids(&data), ["minecraft:piglin"]);
    }

    fn block_entity_nbt(id: &str, position: BlockPos) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", id.to_string());
        nbt.put_int("x", position.0.x);
        nbt.put_int("y", position.0.y);
        nbt.put_int("z", position.0.z);
        nbt
    }

    /// A chunk can be written out on unload before `save_block_entities` runs, so the
    /// copy it holds after an update must be the saved form, not the client one.
    #[tokio::test]
    async fn updated_block_entity_keeps_its_saved_fields_in_the_chunk() {
        let folder = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&folder);
        let chunk_pos = pumpkin_util::math::vector2::Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .insert(chunk_pos, ChunkData::empty_sync(0, 0));
        let position = BlockPos::new(1, 64, 1);
        let mut nbt = block_entity_nbt("minecraft:chest", position);
        nbt.put_string("LootTable", "minecraft:chests/simple_dungeon".to_string());
        let chest = crate::block::entities::block_entity_from_nbt(&nbt).unwrap();

        world.update_block_entity(&chest);

        let saved = world
            .level
            .loaded_chunks
            .get(&chunk_pos)
            .and_then(|chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap()
                    .get(&position)
                    .cloned()
            })
            .unwrap()
            .into_nbt();
        assert_eq!(
            saved.get_string("LootTable"),
            Some("minecraft:chests/simple_dungeon")
        );
        world.level.shutdown().await;
    }

    /// Tags a loaded block entity does not write itself, like a container's `CustomName`,
    /// are saved again unchanged.
    #[tokio::test]
    async fn loaded_block_entity_keeps_tags_it_does_not_model() {
        let folder = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&folder);
        let chunk_pos = pumpkin_util::math::vector2::Vector2::new(0, 0);
        let chunk = ChunkData::empty_sync(0, 0);
        let position = BlockPos::new(1, 64, 1);
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, Block::CHEST.default_state.id);
        let mut nbt = block_entity_nbt("minecraft:chest", position);
        nbt.put_string("CustomName", "Treasure".to_string());
        chunk
            .pending_block_entities
            .lock()
            .unwrap()
            .insert(position, nbt.into());
        world.level.loaded_chunks.insert(chunk_pos, chunk);

        let chest = world.get_block_entity(&position).unwrap();
        world.update_block_entity(&chest);

        let saved = world
            .level
            .loaded_chunks
            .get(&chunk_pos)
            .and_then(|chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap()
                    .get(&position)
                    .cloned()
            })
            .unwrap()
            .into_nbt();
        assert_eq!(saved.get_string("CustomName"), Some("Treasure"));
        world.level.shutdown().await;
    }

    fn chest_world(folder: &tempfile::TempDir) -> (Arc<World>, Arc<ChunkData>, BlockPos) {
        let world = crate::entity::ai::test_support::world(folder);
        let chunk = ChunkData::empty_sync(0, 0);
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, Block::CHEST.default_state.id);
        world.level.loaded_chunks.insert(
            pumpkin_util::math::vector2::Vector2::new(0, 0),
            chunk.clone(),
        );
        (world, chunk, BlockPos::new(1, 64, 1))
    }

    fn saved_block_entities(chunk: &ChunkData) -> Vec<NbtCompound> {
        let saved = ChunkData::internal_from_bytes(
            &chunk.internal_to_bytes(),
            pumpkin_util::math::vector2::Vector2::new(0, 0),
        )
        .unwrap();
        saved
            .block_entity_nbt()
            .into_iter()
            .map(|(_, nbt)| nbt)
            .collect()
    }

    /// An added block entity is serialized only when its chunk is saved, with the fields the
    /// world keeps beside it.
    #[tokio::test]
    async fn chunk_saves_a_block_entity_it_never_serialized() {
        let folder = tempfile::tempdir().unwrap();
        let (world, chunk, position) = chest_world(&folder);
        let mut nbt = block_entity_nbt("minecraft:chest", position);
        nbt.put_string("LootTable", "minecraft:chests/simple_dungeon".to_string());
        let mut custom_data = NbtCompound::new();
        custom_data.put_int("plugin:key", 7);
        world
            .custom_block_entity_data
            .insert(position, custom_data.clone());

        world.add_block_entity(crate::block::entities::block_entity_from_nbt(&nbt).unwrap());

        assert!(matches!(
            chunk.pending_block_entities.lock().unwrap().get(&position),
            Some(ChunkBlockEntity::Live(_))
        ));
        let saved = saved_block_entities(&chunk);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].get_string("id"), Some("minecraft:chest"));
        assert_eq!(
            saved[0].get_string("LootTable"),
            Some("minecraft:chests/simple_dungeon")
        );
        assert_eq!(
            saved[0].get_compound("PumpkinCustomData"),
            Some(&custom_data)
        );
        world.level.shutdown().await;
    }

    /// A block entity added and removed before its chunk is saved leaves nothing behind to
    /// save or to load again.
    #[tokio::test]
    async fn block_entity_removed_in_the_tick_it_was_added_leaves_no_data() {
        let folder = tempfile::tempdir().unwrap();
        let (world, chunk, position) = chest_world(&folder);
        let nbt = block_entity_nbt("minecraft:chest", position);

        world.add_block_entity(crate::block::entities::block_entity_from_nbt(&nbt).unwrap());
        world.remove_block_entity(&position);

        assert!(chunk.pending_block_entities.lock().unwrap().is_empty());
        assert!(saved_block_entities(&chunk).is_empty());
        assert!(world.get_block_entity(&position).is_none());
        world.level.shutdown().await;
    }

    #[test]
    fn migration_drops_pending_block_entities_that_do_not_match_the_block() {
        let chunk = ChunkData::empty(0, 0);
        let cases = [
            (1, &Block::CHEST, "minecraft:chest", true),
            (2, &Block::CHEST, "chest", true),
            // Pumpkin keeps bed block entities for Bedrock and older Java clients.
            (3, &Block::RED_BED, "minecraft:bed", true),
            (4, &Block::STRAW_BED, "minecraft:bed", true),
            (5, &Block::STONE, "minecraft:bed", false),
            (6, &Block::CHEST, "minecraft:beacon", false),
            (7, &Block::IRON_BLOCK, "minecraft:beacon", false),
        ];
        let mut pending = chunk.pending_block_entities.lock().unwrap();
        for &(x, block, id, _) in &cases {
            let position = BlockPos::new(x, 64, x);
            chunk
                .section
                .set_block_absolute_y(x as usize, 64, x as usize, block.default_state.id);
            pending.insert(position, block_entity_nbt(id, position).into());
        }
        drop(pending);

        let positions = remove_invalid_pending_block_entities(&chunk);

        let pending = chunk.pending_block_entities.lock().unwrap();
        for &(x, block, id, kept) in &cases {
            let position = BlockPos::new(x, 64, x);
            assert_eq!(
                pending.contains_key(&position),
                kept,
                "{id} on {}",
                block.name
            );
            assert_eq!(
                positions.contains(&position),
                kept,
                "{id} on {}",
                block.name
            );
        }
        assert_eq!(positions.len(), pending.len());
        assert!(chunk.is_dirty());
    }

    #[test]
    fn liquid_block_states_preserve_source_flow_and_falling_depths() {
        // Liquid block level and fluid amount are different: all falling levels
        // resolve to amount 8, rather than wrapping through the fluid state array.
        let amounts = [8, 7, 6, 5, 4, 3, 2, 1, 8, 8, 8, 8, 8, 8, 8, 8];
        for (block, expected_fluid) in [
            (&Block::WATER, &Fluid::FLOWING_WATER),
            (&Block::LAVA, &Fluid::FLOWING_LAVA),
        ] {
            for (level, amount) in amounts.into_iter().enumerate() {
                let id = WaterLikeProperties { level: level as u8 }.to_state_id(block);
                let (fluid, state) = World::fluid_state_from_block_state(id);
                assert_eq!(fluid.id, expected_fluid.id);
                assert_eq!(state.level, amount);
                assert!((state.height - f32::from(amount) / 9.0).abs() < f32::EPSILON);
                assert_eq!(state.is_source, level == 0);
                assert_eq!(state.is_still, level == 0);
                assert_eq!(state.falling, level >= 8);
                assert!(!state.is_empty);
                assert_eq!(
                    state.block_state_id,
                    WaterLikeProperties {
                        level: level.min(8) as u8
                    }
                    .to_state_id(block)
                );
            }
        }
    }

    #[test]
    fn aquatic_and_waterlogged_blocks_contain_source_water() {
        let wet_stairs = Block::OAK_STAIRS
            .set_waterlogged(Block::OAK_STAIRS.default_state.id, true)
            .unwrap();
        for id in [
            Block::KELP.default_state.id,
            Block::KELP_PLANT.default_state.id,
            Block::SEAGRASS.default_state.id,
            Block::TALL_SEAGRASS.default_state.id,
            Block::BUBBLE_COLUMN.default_state.id,
            wet_stairs,
        ] {
            let (fluid, state) = World::fluid_state_from_block_state(id);
            assert!(fluid.matches_type(&Fluid::WATER));
            assert!(state.is_source && state.is_still && !state.is_empty && !state.falling);
            assert_eq!(state.level, 8);
            assert!((state.height - 8.0 / 9.0).abs() < f32::EPSILON);
        }

        for block in [&Block::AIR, &Block::OAK_STAIRS, &Block::WATER_CAULDRON] {
            let (fluid, state) = World::fluid_state_from_block_state(block.default_state.id);
            assert_eq!(fluid.id, Fluid::EMPTY.id);
            assert!(state.is_empty);
            assert_eq!(state.height, 0.0);
        }
    }

    #[test]
    fn a_shapeless_block_never_stops_a_ray() {
        // The ray always starts inside a block, usually air, and that block must not
        // count as a hit or every raycast would stop where it began.
        let pos = BlockPos::new(10, 64, 10);
        let from = pumpkin_util::math::vector3::Vector3::new(10.5, 64.5, 10.5);
        let to = pumpkin_util::math::vector3::Vector3::new(20.5, 64.5, 10.5);

        assert!(
            super::World::clip_outline_shapes(Block::AIR.default_state, &pos, from, to).is_none()
        );
        assert!(
            super::World::clip_outline_shapes(Block::STONE.default_state, &pos, from, to).is_some()
        );
    }

    #[test]
    fn bedrock_block_breaking_rate_uses_progress_per_tick() {
        assert_eq!(bedrock_block_breaking_rate(0.0), 0);
        assert_eq!(bedrock_block_breaking_rate(1.0 / 30.0), 2_184);
        assert_eq!(bedrock_block_breaking_rate(1.0), 65_535);
    }

    #[test]
    fn bedrock_double_chest_block_actor_identifies_pair_and_lead() {
        let position = BlockPos::new(5, 64, 7);
        let properties = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Right,
            waterlogged: false,
        };
        let actor =
            bedrock_chest_block_actor(properties.to_state_id(&Block::CHEST), position).unwrap();

        assert_eq!(actor.get_int("pairx"), Some(4));
        assert_eq!(actor.get_int("pairz"), Some(7));
        assert_eq!(actor.get_bool("pairlead"), Some(true));
    }

    #[test]
    fn game_rules_registry() {
        use pumpkin_data::game_rules::{GameRule, GameRuleRegistry, GameRuleValue};

        let mut registry = GameRuleRegistry::default();
        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(!v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get_mut(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => *v = true,
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 3),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get_mut(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => *v = 20,
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 20),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }
    }

    #[tokio::test]
    async fn listener_collision_changes_in_ticking_chunks_invalidate_nearby_routes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity,
            ai::{
                pathfinder::{Navigator, node::Node, path::Path},
                test_support::world,
            },
            passive::cow::CowEntity,
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
        use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
        use std::sync::Arc;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world.set_world_age(21);
        let chunk = Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(0, 0));
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        cow.mob_entity.set_no_ai(true);
        let mut route = Path::new(
            vec![
                Node::new(BlockPos::new(0, 64, 0)),
                Node::new(BlockPos::new(4, 64, 0)),
                Node::new(BlockPos::new(8, 64, 0)),
            ],
            BlockPos::new(8, 64, 0),
            true,
        );
        route.set_next_node_index(1);
        {
            let mut nav = cow
                .mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *nav = Navigator::flying();
            nav.move_to_path(Some(route), 1.0, &cow.mob_entity.living_entity)
        };
        world.entities.store(Arc::new(vec![cow.clone()]));
        let next_node_index = || {
            cow.mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_path()
                .map(Path::get_next_node_index)
        };
        let near = BlockPos::new(4, 64, 0);
        let flags = BlockFlags::NOTIFY_LISTENERS
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&near, Block::STONE.default_state.id, flags);
        assert_eq!(next_node_index(), Some(1));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk);
        world.update_active_chunks();
        world.set_block_state(&near, Block::DIRT.default_state.id, flags);
        world.set_block_state(
            &near,
            Block::AIR.default_state.id,
            flags & !BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &BlockPos::new(15, 64, 0),
            Block::STONE.default_state.id,
            flags,
        );
        assert_eq!(next_node_index(), Some(1));
        world.set_block_state(&near, Block::STONE.default_state.id, flags);
        let index = next_node_index();
        world.level.shutdown().await;
        assert_eq!(index, Some(0));
        assert!(cow.mob_entity.is_no_ai());
        Ok(())
    }
    #[tokio::test]
    async fn removal_clears_brain_memories_after_unload_serialization()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, RemovalReason,
            ai::{
                brain::memory::{GlobalPos, types},
                test_support::world,
            },
            passive::cow::CowEntity,
        };
        use pumpkin_data::{dimension::Dimension, entity::EntityType};
        use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
        use std::sync::Arc;
        for unload in [false, true] {
            let folder = tempfile::tempdir()?;
            let world = world(&folder);
            let cow = CowEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::COW,
            ));
            cow.mob_entity.with_brain(cow.as_ref(), |brain| {
                brain.register_memory(types::HOME.id());
                brain.set(
                    types::HOME,
                    GlobalPos::new(&Dimension::OVERWORLD, BlockPos::new(3, 64, 4)),
                );
            });
            world.entities.store(Arc::new(vec![cow.clone()]));
            if unload {
                world.remove_entities_in_chunks([Vector2::new(0, 0)]).await;
                let chunk = world.level.get_entity_chunk(Vector2::new(0, 0)).await;
                let saved_home = {
                    let records = chunk
                        .data
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    records
                        .first()
                        .and_then(|record| record.get_compound("Brain"))
                        .and_then(|brain| brain.get_compound("memories"))
                        .is_some_and(|memories| memories.get(types::HOME.id().name()).is_some())
                };
                assert!(saved_home);
                assert!(
                    cow.get_entity().removal_reason.load() == Some(RemovalReason::UnloadedToChunk)
                );
                cow.get_entity().remove();
                assert!(
                    cow.get_entity().removal_reason.load() == Some(RemovalReason::UnloadedToChunk)
                );
            } else {
                cow.get_entity().remove();
            }
            let retained_memory = cow.mob_entity.with_brain(cow.as_ref(), |brain| {
                brain.has_memory_value(types::HOME.id())
            });
            assert!(!retained_memory);
            assert!(cow.get_entity().is_removed());
            assert!(world.get_entity_by_id(cow.get_entity().entity_id).is_none());
            world.level.shutdown().await;
        }
        Ok(())
    }
    #[tokio::test]
    async fn forced_chunk_entities_survive_autosave_and_memory_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{Entity, EntityBase, ai::test_support::world, passive::cow::CowEntity};
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
        use std::sync::Arc;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let chunk = Vector2::new(0, 0);
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk);
        world.update_active_chunks();
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![cow.clone()]));

        // The autosave loads the entity chunk; the next memory cleanup used to unload it.
        world.autosave_entities().await;
        let cleaned = world.clean_memory();
        world.remove_entities_in_chunks(&cleaned).await;
        world.level.clean_entity_chunks(&cleaned);

        let cow_id = cow.get_entity().entity_id;
        let alive = !cow.get_entity().is_removed() && world.get_entity_by_id(cow_id).is_some();
        world.level.shutdown().await;
        assert!(alive);
        Ok(())
    }

    // An entity that walked into a chunk whose entities were never loaded must still unload
    // once nothing uses that chunk.
    #[tokio::test]
    async fn memory_cleanup_unloads_entities_of_chunks_without_entity_chunk()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, RemovalReason, ai::test_support::world, passive::cow::CowEntity,
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
        use std::sync::Arc;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(40.5, 64.0, 40.5),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![cow.clone()]));

        let cleaned = world.clean_memory();
        world.remove_entities_in_chunks(&cleaned).await;
        let saved = world
            .level
            .get_entity_chunk_sync(&Vector2::new(2, 2))
            .map(|chunk| {
                chunk
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
            });
        world.level.clean_entity_chunks(&cleaned);
        let unloaded = world
            .level
            .get_entity_chunk_sync(&Vector2::new(2, 2))
            .is_none();

        let removal = cow.get_entity().removal_reason.load();
        world.level.shutdown().await;
        assert!(unloaded);
        assert_eq!(saved, Some(1));
        assert!(removal == Some(RemovalReason::UnloadedToChunk));
        assert!(world.get_entity_by_id(cow.get_entity().entity_id).is_none());
        Ok(())
    }

    // A chunk that dropped below full stays in memory for a while; its entities unload anyway.
    #[tokio::test]
    async fn memory_cleanup_unloads_entities_of_chunks_below_full()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{Entity, EntityBase, ai::test_support::world, passive::cow::CowEntity};
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
        use pumpkin_world::{chunk::ChunkData, chunk_system::ChunkLoading};
        use std::sync::Arc;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let full = Vector2::new(0, 0);
        let below_full = Vector2::new(2, 0);
        for pos in [full, below_full] {
            world
                .level
                .loaded_chunks
                .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
        }
        // A ticket at full level for chunk 0 leaves chunk 2 two levels below full.
        world
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_ticket(full, ChunkLoading::FULL_CHUNK_LEVEL);
        let cow_at = |x: f64| {
            CowEntity::new(Entity::new(
                world.clone(),
                Vector3::new(x, 64.0, 0.5),
                &EntityType::COW,
            ))
        };
        let kept = cow_at(0.5);
        let unloaded = cow_at(32.5);
        world
            .entities
            .store(Arc::new(vec![kept.clone(), unloaded.clone()]));

        let cleaned = world.clean_memory();
        world.remove_entities_in_chunks(&cleaned).await;
        world.level.clean_entity_chunks(&cleaned);

        let kept_live = !kept.get_entity().is_removed();
        let unloaded_removed = unloaded.get_entity().is_removed();
        world.level.shutdown().await;
        assert!(kept_live);
        assert!(unloaded_removed);
        Ok(())
    }

    #[tokio::test]
    async fn removing_a_wither_clears_its_bossbar_registration_without_dropping_loot()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, ai::test_support::world, boss::wither::WitherEntity,
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::vector3::Vector3;
        use std::sync::Arc;
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let wither = WitherEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::WITHER,
        ));
        wither
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(uuid::Uuid::new_v4());
        world.entities.store(Arc::new(vec![wither.clone()]));
        wither.get_entity().remove();
        let empty = wither
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let no_entities = world.entities.load().is_empty();
        world.level.shutdown().await;
        assert!(empty);
        assert!(no_entities);
        Ok(())
    }
}
