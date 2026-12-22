use std::{cell::Cell, ffi::c_void, ptr};

use ::vst3::Steinberg::Vst::{
    BusDirections_::{kInput, kOutput},
    IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentTrait,
    ProcessModes_::{kOffline, kPrefetch, kRealtime},
    ProcessSetup,
    SpeakerArr::*,
    SpeakerArrangement,
};
use ::vst3::Steinberg::{
    IPluginBaseTrait, IPluginFactory, IPluginFactoryTrait, PClassInfo, kInvalidArgument,
    kResultFalse, kResultOk,
};
use ::vst3::{ComPtr, Interface};

thread_local! {
    pub(super) static OBSERVED: Cell<Option<Vec<u32>>> = const { Cell::new(None) };
    pub(super) static OBSERVED_MODE: Cell<Option<nice_plug::prelude::ProcessMode>> =
        const { Cell::new(None) };
}

struct Instance {
    component: ComPtr<IComponent>,
    processor: ComPtr<IAudioProcessor>,
}

impl Instance {
    unsafe fn from_factory(raw: *mut c_void) -> Self {
        unsafe {
            let factory = ComPtr::<IPluginFactory>::from_raw(raw.cast()).unwrap();
            let mut info: PClassInfo = std::mem::zeroed();
            assert_eq!(factory.getClassInfo(0, &mut info), kResultOk);
            let mut raw_component = ptr::null_mut();
            assert_eq!(
                factory.createInstance(
                    info.cid.as_ptr(),
                    IComponent::IID.as_ptr().cast(),
                    &mut raw_component
                ),
                kResultOk
            );
            let component = ComPtr::<IComponent>::from_raw(raw_component.cast()).unwrap();
            Self::from_component(component)
        }
    }

    unsafe fn from_component(component: ComPtr<IComponent>) -> Self {
        unsafe {
            assert_eq!(component.initialize(ptr::null_mut()), kResultOk);
            let processor = component.cast::<IAudioProcessor>().unwrap();
            let instance = Self {
                component,
                processor,
            };
            instance.set_mode(kRealtime as i32);
            instance
        }
    }

    fn set_mode(&self, mode: i32) {
        let mut setup = ProcessSetup {
            processMode: mode,
            symbolicSampleSize: 0,
            maxSamplesPerBlock: 128,
            sampleRate: 48000.0,
        };
        unsafe { assert_eq!(self.processor.setupProcessing(&mut setup), kResultOk) };
    }

    fn set(&self, inputs: &mut [SpeakerArrangement], mut output: SpeakerArrangement) -> i32 {
        unsafe {
            self.processor.setBusArrangements(
                inputs.as_mut_ptr(),
                inputs.len() as i32,
                &mut output,
                1,
            )
        }
    }

    fn get(&self, direction: i32, index: i32) -> Result<SpeakerArrangement, i32> {
        let mut mask = 0;
        match unsafe {
            self.processor
                .getBusArrangement(direction, index, &mut mask)
        } {
            code if code == kResultOk => Ok(mask),
            code => Err(code),
        }
    }

    fn activate(&self) {
        unsafe {
            assert_eq!(self.component.setActive(1), kResultOk);
            assert_eq!(self.component.setActive(0), kResultOk);
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe { self.component.terminate() };
    }
}

const INPUT: i32 = kInput as i32;
const OUTPUT: i32 = kOutput as i32;

#[test]
fn default_and_negotiated_buses_reach_activation_in_channel_order() {
    let instance = unsafe { Instance::from_factory(super::GetPluginFactory()) };
    let atmos = &[0, 1, 2, 3, 4, 5, 9, 10, 12, 14, 15, 17][..];
    assert_eq!(instance.get(INPUT, 0), Ok(k71_4));
    assert_eq!(instance.get(OUTPUT, 0), Ok(k71_4));
    instance.activate();
    assert_eq!(OBSERVED.take().as_deref(), Some(atmos));

    for (main, expected) in [
        (kMono, &[19][..]),
        (kStereo, &[0, 1]),
        (k71_4, atmos),
        (k51_4, &[0, 1, 2, 3, 4, 5, 12, 14, 15, 17]),
        (k71_2, &[0, 1, 2, 3, 4, 5, 9, 10, 24, 25]),
    ] {
        for aux in [Some(kMono), Some(kStereo), None] {
            let mut inputs = vec![main];
            inputs.extend(aux);
            assert_eq!(instance.set(&mut inputs, main), kResultOk);
            assert_eq!(instance.get(INPUT, 0), Ok(main));
            assert_eq!(instance.get(OUTPUT, 0), Ok(main));
            assert_eq!(instance.get(INPUT, 1), aux.ok_or(kInvalidArgument));
            instance.activate();
            assert_eq!(OBSERVED.take().as_deref(), Some(expected));
        }
    }
}

#[test]
fn activation_sees_the_processing_mode_the_host_just_set() {
    use nice_plug::prelude::ProcessMode;

    let instance = unsafe { Instance::from_factory(super::GetPluginFactory()) };
    for (mode, expected) in [
        (kOffline, ProcessMode::Offline),
        (kRealtime, ProcessMode::Realtime),
        (kPrefetch, ProcessMode::Buffered),
        (kOffline, ProcessMode::Offline),
        (kRealtime, ProcessMode::Realtime),
    ] {
        instance.set_mode(mode as i32);
        instance.activate();
        assert_eq!(OBSERVED_MODE.take(), Some(expected));
    }
}

#[test]
fn activation_sees_independent_main_input_and_output_speakers() {
    use nice_plug::prelude::*;
    use std::sync::Arc;

    thread_local! {
        static OUTPUT_BITS: Cell<Option<Vec<u32>>> = const { Cell::new(None) };
    }

    #[derive(Default)]
    struct BusProbe;
    impl Plugin for BusProbe {
        const NAME: &'static str = "Main bus probe";
        const VENDOR: &'static str = super::Probe::VENDOR;
        const URL: &'static str = "";
        const EMAIL: &'static str = "";
        const VERSION: &'static str = super::Probe::VERSION;
        const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = super::Probe::AUDIO_IO_LAYOUTS;
        type Editor = ();
        type SysExMessage = ();
        type BackgroundTask = ();

        fn params(&self) -> Arc<dyn Params> {
            super::Probe.params()
        }

        fn activate(
            &mut self,
            _: &AudioIOLayout,
            _: &BufferConfig,
            context: &mut impl ActivateContext<Self>,
        ) -> bool {
            OBSERVED.set(main_input_speaker_bits(context));
            OUTPUT_BITS.set(main_output_speaker_bits(context));
            true
        }

        fn process(
            &mut self,
            _: &mut Buffer,
            _: &mut AuxiliaryBuffers,
            _: &mut impl ProcessContext<Self>,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
    }
    impl Vst3Plugin for BusProbe {
        const VST3_CLASS_ID: [u8; 16] = *b"MainBusMaskProbe";
        const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = super::Probe::VST3_SUBCATEGORIES;
    }

    let wrapper = ::vst3::ComWrapper::new(nice_plug::wrapper::vst3::Wrapper::<BusProbe>::new());
    let component = wrapper.to_com_ptr::<IComponent>().unwrap();
    let instance = unsafe { Instance::from_component(component) };
    instance.activate();
    let atmos = vec![0, 1, 2, 3, 4, 5, 9, 10, 12, 14, 15, 17];
    assert_eq!(OBSERVED.take().as_ref(), Some(&atmos));
    assert_eq!(OUTPUT_BITS.take(), Some(atmos));
    assert_eq!(instance.set(&mut [k71_2], k51_4), kResultOk);
    instance.activate();
    assert_eq!(OBSERVED.take(), Some(vec![0, 1, 2, 3, 4, 5, 9, 10, 24, 25]));
    assert_eq!(
        OUTPUT_BITS.take(),
        Some(vec![0, 1, 2, 3, 4, 5, 12, 14, 15, 17])
    );
}

#[test]
fn refusal_preserves_each_bus_and_other_instances() {
    let instance = unsafe { Instance::from_factory(super::GetPluginFactory()) };
    let other = unsafe { Instance::from_factory(super::GetPluginFactory()) };
    assert_eq!(instance.set(&mut [k51_4, kStereoWide], k71_2), kResultOk);
    assert_eq!(instance.set(&mut [k51], k51), kResultFalse);
    assert_eq!(instance.set(&mut [k71_2, k51], k51_4), kResultFalse);
    assert_eq!(instance.set(&mut [k71_2], kStereo), kResultFalse);
    assert_eq!(instance.get(INPUT, 0), Ok(k51_4));
    assert_eq!(instance.get(INPUT, 1), Ok(kStereoWide));
    assert_eq!(instance.get(OUTPUT, 0), Ok(k71_2));
    assert_eq!(instance.get(INPUT, -1), Err(kInvalidArgument));
    assert_eq!(other.get(INPUT, 0), Ok(k71_4));
    instance.activate();
    assert_eq!(
        OBSERVED.take(),
        Some(vec![0, 1, 2, 3, 4, 5, 12, 14, 15, 17])
    );
}

#[cfg(windows)]
#[test]
#[ignore = "requires the built surround_probe.vst3 in SURROUND_PROBE_VST3"]
fn load_vst3_factory() {
    use windows::Win32::{
        Foundation::FreeLibrary,
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    };
    use windows::core::{HSTRING, s};

    let path = std::env::var_os("SURROUND_PROBE_VST3").unwrap();
    unsafe {
        let module = LoadLibraryW(&HSTRING::from(path.as_os_str())).unwrap();
        let symbol = GetProcAddress(module, s!("GetPluginFactory")).unwrap();
        let factory: extern "system" fn() -> *mut c_void = std::mem::transmute(symbol);
        {
            let instance = Instance::from_factory(factory());
            assert_eq!(instance.set(&mut [k71_4], k71_4), kResultOk);
            assert_eq!(instance.get(INPUT, 0), Ok(k71_4));
            assert_eq!(instance.get(OUTPUT, 0), Ok(k71_4));
            instance.activate();
        }
        FreeLibrary(module).unwrap();
    }
}
