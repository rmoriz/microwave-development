require 'tmpdir'

require_relative 'spec_helper'

describe Microwave::Upgrade do
  it 'extracts the version from the release asset name' do
    expect(described_class.version_from_asset('microwave-server_0.8.0_amd64.deb')).to eq('0.8.0')
    expect(described_class.version_from_asset('microwave-server_1.2.3_arm64.deb')).to eq('1.2.3')
    expect(described_class.version_from_asset('something-else.deb')).to be_nil
  end

  it 'maps the node machine onto the Debian architecture' do
    expect(described_class.deb_arch('x86_64')).to eq('amd64')
    expect(described_class.deb_arch('aarch64')).to eq('arm64')
    expect { described_class.deb_arch('s390x') }.to raise_error(RuntimeError, /no build for machine s390x/)
  end

  it 'detects a downgrade numerically' do
    expect(described_class.downgrade?('0.10.0', '0.9.0')).to be(false)
    expect(described_class.downgrade?('0.9.0', '0.10.0')).to be(true)
    expect(described_class.downgrade?('0.8.0', '0.8.0')).to be(false)
    expect(described_class.downgrade?('', '0.8.0')).to be(false)
  end

  it 'ignores a Debian revision when comparing' do
    expect(described_class.downgrade?('0.8.0-1', '0.8.0')).to be(false)
  end

  it 'sanitizes a version for a filename' do
    expect(described_class.filename_version('0.8.0+build/2')).to eq('0.8.0_build_2')
    expect(described_class.filename_version('')).to eq('manual')
  end

  describe '.marker_state' do
    around do |example|
      Dir.mktmpdir do |dir|
        @dir = dir
        example.run
      end
    end

    def write(name, value)
      File.write(File.join(@dir, name), value)
    end

    it 'requires a rollback when the failed marker exists' do
      write('ROLLBACK_REQUIRED', "0.8.0\n")
      expect(described_class.marker_state(@dir, '0.8.0', '0.8.0')).to eq(:rollback_required)
    end

    it 'flags an active rollback for another declared version' do
      write('ROLLBACK_ACTIVE', '0.7.2')
      expect(described_class.marker_state(@dir, '0.8.0', '0.7.2')).to eq(:rollback_active)
    end

    it 'clears the active marker when the package is on the declared version' do
      write('ROLLBACK_ACTIVE', '0.7.2')
      expect(described_class.marker_state(@dir, '0.7.2', '0.7.2')).to eq(:clear_active)
    end

    it 'leaves the active marker alone when the package is not on the declared version' do
      write('ROLLBACK_ACTIVE', '0.7.2')
      expect(described_class.marker_state(@dir, '0.7.2', '0.6.0')).to eq(:none)
    end

    it 'does nothing without markers' do
      expect(described_class.marker_state(@dir, '0.8.0', '0.7.2')).to eq(:none)
    end
  end
end
